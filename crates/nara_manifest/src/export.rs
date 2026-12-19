use super::{ProjectDelivery, TargetProfileId};

/// The standard uncompressed Web pack budget, including its boot index.
pub const DEFAULT_SEGMENT_MIB: u32 = 512;

/// Canonical export inputs before Cargo adds the selected binary's required features.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedExportProfile {
    pub preset: Option<String>,
    pub target: TargetProfileId,
    pub features: Vec<String>,
    pub feature_tags: Vec<String>,
    pub texture_profile: Option<String>,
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
    #[error("unknown texture profile {0:?}")]
    UnknownTextureProfile(String),
    #[error("unknown audio profile {0:?}")]
    UnknownAudioProfile(String),
    #[error("max_segment_mib must be between 1 and {DEFAULT_SEGMENT_MIB}, got {0}")]
    InvalidSegmentLimit(u32),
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

impl<A> ProjectDelivery<A> {
    /// Named presets replace the base feature list. An explicit target must agree
    /// with the selected preset, including when it came from default_preset.
    pub fn resolve_export_profile(
        &self,
        preset: Option<&str>,
        explicit_target: Option<TargetProfileId>,
    ) -> Result<ResolvedExportProfile, ManifestError> {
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
            if let Some(texture) = selected.texture_profile.as_deref()
                && !matches!(
                    texture,
                    "default" | "rgba8" | "bc" | "bc7" | "etc2" | "astc"
                )
            {
                return Err(ManifestError::UnknownTextureProfile(texture.into()));
            }
            if let Some(audio) = selected.audio_profile.as_deref()
                && !matches!(audio, "default" | "pcm" | "vorbis" | "opus")
            {
                return Err(ManifestError::UnknownAudioProfile(audio.into()));
            }
            if let Some(limit) = selected.max_segment_mib
                && !(1..=DEFAULT_SEGMENT_MIB).contains(&limit)
            {
                return Err(ManifestError::InvalidSegmentLimit(limit));
            }
            ResolvedExportProfile {
                preset: Some(name.into()),
                target: TargetProfileId(target.into()),
                features: selected.features.clone(),
                feature_tags: selected.feature_tags.clone(),
                texture_profile: selected.texture_profile.clone(),
                audio_profile: selected.audio_profile.clone(),
                max_segment_mib: selected.max_segment_mib,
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
        if profile.feature_tags.iter().any(|t| t.trim().is_empty())
            || profile
                .feature_tags
                .windows(2)
                .any(|pair| pair[0] == pair[1])
        {
            return Err(ManifestError::InvalidTags);
        }
        Ok(profile)
    }
}
