use super::{ProjectDelivery, TargetProfileId};

/// The standard uncompressed Web pack budget, including its boot index.
pub const DEFAULT_SEGMENT_MIB: u32 = 512;

/// Inclusive coverage in basis points. Zero disables the minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "u16")]
pub struct GpuCoverageBps(u16);
impl TryFrom<u16> for GpuCoverageBps {
    type Error = ManifestError;
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        if value > 10_000 {
            return Err(ManifestError::InvalidGpuCoverage(value));
        }
        Ok(Self(value))
    }
}
impl GpuCoverageBps {
    pub const fn get(self) -> u16 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "u32")]
pub struct SegmentLimitMib(u32);
impl TryFrom<u32> for SegmentLimitMib {
    type Error = ManifestError;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if !(1..=DEFAULT_SEGMENT_MIB).contains(&value) {
            return Err(ManifestError::InvalidSegmentLimit(value));
        }
        Ok(Self(value))
    }
}
impl SegmentLimitMib {
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Preserve authored order until resolving the canonical export profile.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "Vec<String>")]
pub struct FeatureTags(Vec<String>);
impl TryFrom<Vec<String>> for FeatureTags {
    type Error = ManifestError;
    fn try_from(tags: Vec<String>) -> Result<Self, Self::Error> {
        let mut seen = std::collections::BTreeSet::new();
        if tags
            .iter()
            .any(|tag| tag.trim().is_empty() || !seen.insert(tag))
        {
            return Err(ManifestError::InvalidTags);
        }
        Ok(Self(tags))
    }
}
impl FeatureTags {
    pub fn into_vec(self) -> Vec<String> {
        self.0
    }
}

/// Canonical export inputs before Cargo adds the selected binary's required features.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedExportProfile {
    pub preset: Option<String>,
    pub target: TargetProfileId,
    pub features: Vec<String>,
    pub feature_tags: Vec<String>,
    pub texture_profile: Option<super::TextureProfile>,
    pub audio_profile: Option<String>,
    pub max_segment_mib: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("unknown export preset {0:?}")]
    UnknownPreset(String),
    #[error("unsupported export target {0:?}, expected host or web")]
    UnsupportedTarget(String),
    #[error(
        "export preset {preset:?} targets {target}, conflicting with explicit target {explicit}"
    )]
    TargetConflict {
        preset: String,
        target: String,
        explicit: String,
    },
    #[error("unknown audio profile {0:?}")]
    UnknownAudioProfile(String),
    #[error("max_segment_mib must be between 1 and {DEFAULT_SEGMENT_MIB}, got {0}")]
    InvalidSegmentLimit(u32),
    #[error("min_gpu_coverage_bps must be at most 10000, got {0}")]
    InvalidGpuCoverage(u16),
    #[error("{0}: expected a finite nonnegative budget limit")]
    InvalidBudgetLimit(&'static str),
    #[error("min_drs_scale_bps must be in 1..=10000")]
    InvalidDrsScale,
    #[error("export features must contain a non-whitespace character")]
    EmptyFeature,
    #[error("feature_tags must be nonempty and unique")]
    InvalidTags,
}

fn canonical_target(id: &TargetProfileId) -> Result<&'static str, ManifestError> {
    match id.as_str() {
        "host" => Ok("host"),
        "web" | "wasm32-unknown-unknown" => Ok("web"),
        other => Err(ManifestError::UnsupportedTarget(other.into())),
    }
}

pub(super) fn validate_features(features: &[String]) -> Result<(), ManifestError> {
    if features.iter().any(|feature| {
        feature.is_empty()
            || feature
                .chars()
                .any(|ch| ch.is_whitespace() || ch == ',' || ch.is_control())
    }) {
        return Err(ManifestError::EmptyFeature);
    }
    Ok(())
}

pub(super) fn validate_audio(audio: Option<&str>) -> Result<(), ManifestError> {
    if let Some(audio) = audio
        && !matches!(audio, "default" | "pcm" | "vorbis" | "opus")
    {
        return Err(ManifestError::UnknownAudioProfile(audio.into()));
    }
    Ok(())
}

impl<A> ProjectDelivery<A> {
    /// Named presets replace the base feature list. An explicit target must agree
    /// with the selected preset, including when it came from default_preset.
    pub fn resolve_export_profile(
        &self,
        preset: Option<&str>,
        explicit_target: Option<TargetProfileId>,
    ) -> Result<ResolvedExportProfile, ManifestError> {
        validate_features(&self.features)?;
        if let Some(web) = &self.web_features {
            validate_features(web)?;
        }
        for entry in self.presets.values() {
            validate_audio(entry.audio_profile.as_deref())?;
            validate_features(&entry.features)?;
        }
        let explicit = explicit_target.as_ref().map(canonical_target).transpose()?;
        let mut profile = if let Some(name) = preset.or(self.default_preset.as_deref()) {
            let selected = self
                .presets
                .get(name)
                .ok_or_else(|| ManifestError::UnknownPreset(name.into()))?;
            let target = canonical_target(&selected.target)?;
            if let Some(explicit) = explicit
                && explicit != target
            {
                return Err(ManifestError::TargetConflict {
                    preset: name.into(),
                    target: target.into(),
                    explicit: explicit.into(),
                });
            }
            ResolvedExportProfile {
                preset: Some(name.into()),
                target: TargetProfileId(target.into()),
                features: selected.features.clone(),
                feature_tags: FeatureTags::try_from(selected.feature_tags.clone())?.into_vec(),
                texture_profile: selected.texture_profile,
                audio_profile: selected.audio_profile.clone(),
                max_segment_mib: selected
                    .max_segment_mib
                    .map(SegmentLimitMib::try_from)
                    .transpose()?
                    .map(SegmentLimitMib::get),
            }
        } else {
            let target = explicit.unwrap_or("host");
            let features = if target == "web" {
                self.web_features.as_ref().unwrap_or(&self.features)
            } else {
                &self.features
            };
            ResolvedExportProfile {
                preset: None,
                target: TargetProfileId(target.into()),
                features: features.clone(),
                feature_tags: Vec::new(),
                texture_profile: None,
                audio_profile: None,
                max_segment_mib: None,
            }
        };
        if profile.target.as_str() == "web" {
            profile.max_segment_mib.get_or_insert(DEFAULT_SEGMENT_MIB);
        }
        profile.features.sort_unstable();
        profile.features.dedup();
        profile.feature_tags.sort_unstable();
        Ok(profile)
    }
}
