//! Structured 2D editor viewport capability manifest and scene support reporting.
//!
//! Keeps unsupported 2D authored components visible with explicit reasons instead of
//! silently vanishing in the static 2D scene preview.

use std::collections::{BTreeMap, BTreeSet};

use nara_core::EntityUuid;
use nara_reflect::Schema as _;
use nara_render_data::{
    BackBufferCopy2d, BackBufferSprite2d, Bone2d, CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d,
    LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, Mesh2dSource, MeshSkin2d,
    MultiMesh2d, ParallaxLayer2d, ParticleEmitter2d, Pickable2d, PointLight2d, RenderLayers,
    Skeleton2d, SpotLight2d, SpriteMask2d, SpriteMaskReceiver2d, Trail2d, Unlit2d,
};
use nara_scene::{
    authoring::{ColliderSource, SceneDocument, SpriteSource},
    components::{
        AnimationSource, Camera2dSource, Spline2d, SpriteAnimatorSource, TilemapSource,
    },
    spatial::{Transform2d, Visibility},
};

/// How an authored 2D component is handled in the static 2D editor scene viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preview2dSupportLevel {
    /// Hydrated directly into the 2D preview ECS world and rendered live.
    Supported,
    /// Visualized as an editor overlay or tool preview; runtime simulation runs in Play.
    OverlayOnly,
    /// Authored, saved, and cooked, but intentionally not rendered or simulated in the static 2D viewport.
    PlayOnly,
}

/// Static declaration of how one authored 2D component participates in the 2D scene viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preview2dCapability {
    pub component_id: &'static str,
    pub support: Preview2dSupportLevel,
    pub reason: &'static str,
}

/// One unsupported 2D component observed in a scene document, grouped across its authoring entities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview2dUnsupportedEntry {
    pub component_id: String,
    pub entity_ids: Vec<EntityUuid>,
    pub support: Preview2dSupportLevel,
    pub reason: String,
}

/// Structured summary of 2D preview coverage for a scene document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview2dSupportReport {
    pub supported_components: Vec<String>,
    pub overlay_components: Vec<String>,
    pub unsupported: Vec<Preview2dUnsupportedEntry>,
}

const UNKNOWN_2D_REASON: &str =
    "Not listed in the 2D editor preview capability manifest; evaluated in Play or project runtime";

const PREVIEW_2D_CAPABILITIES: &[Preview2dCapability] = &[
    // Live 2D preview ECS hydration.
    Preview2dCapability {
        component_id: Transform2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "2D local transform propagated into preview world space",
    },
    Preview2dCapability {
        component_id: Visibility::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Hierarchy visibility propagated into the 2D preview",
    },
    Preview2dCapability {
        component_id: SpriteSource::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Hydrated to preview Sprite with orientation, nine-slice, blend mode, normal map/scale, and 2D material",
    },
    Preview2dCapability {
        component_id: TilemapSource::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Hydrated to preview Tilemap across native .tileset.ron, Tiled, and LDtk tileset products",
    },
    Preview2dCapability {
        component_id: PointLight2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Installed as a live 2D point light in the preview lighting pass",
    },
    Preview2dCapability {
        component_id: SpotLight2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Installed as a live 2D spot light in the preview lighting pass",
    },
    Preview2dCapability {
        component_id: LightOccluder2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Installed as a live 2D shadow occluder in the preview lighting pass",
    },
    Preview2dCapability {
        component_id: LightOccluderShape2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Installed as a live 2D rectangle or polygon shadow occluder shape",
    },
    Preview2dCapability {
        component_id: LightShadow2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Installed as live 2D light shadow settings",
    },
    Preview2dCapability {
        component_id: Unlit2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Installed as a live unlit marker exempting the entity from 2D illumination",
    },
    Preview2dCapability {
        component_id: Lighting2d::COMPONENT_ID,
        support: Preview2dSupportLevel::Supported,
        reason: "Synced as ambient 2D illumination onto the 2D preview camera",
    },
    // Editor overlays and interactive scrubbing tools.
    Preview2dCapability {
        component_id: ColliderSource::COMPONENT_ID,
        support: Preview2dSupportLevel::OverlayOnly,
        reason: "Drawn as a 2D collider wireframe overlay; physics simulation runs in Play",
    },
    Preview2dCapability {
        component_id: AnimationSource::COMPONENT_ID,
        support: Preview2dSupportLevel::OverlayOnly,
        reason: "Scrubbed through the Animation timeline preview; runtime playback runs in Play",
    },
    // Intentionally Play-only 2D components (authored, saved, and cooked, not simulated in static 2D preview).
    Preview2dCapability {
        component_id: Camera2dSource::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D preview uses the editor viewport camera; runtime camera routing runs in Play",
    },
    Preview2dCapability {
        component_id: SpriteAnimatorSource::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "Flipbook clip playback is not ticked in the static 2D scene viewport; preview in Flipbook editor or Play",
    },
    Preview2dCapability {
        component_id: ParticleEmitter2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "CPU 2D particle simulation is paused in the static 2D viewport; runs in Play",
    },
    Preview2dCapability {
        component_id: GpuParticleEmitter2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "GPU 2D particle simulation is paused in the static 2D viewport; runs in Play",
    },
    Preview2dCapability {
        component_id: Trail2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D motion trails require continuous runtime motion; runs in Play",
    },
    Preview2dCapability {
        component_id: Mesh2dSource::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "Custom 2D mesh hydration is not wired in the static 2D scene viewport; runs in Play",
    },
    Preview2dCapability {
        component_id: MultiMesh2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "MultiMesh2d instancing is driven by runtime game code; runs in Play",
    },
    Preview2dCapability {
        component_id: Skeleton2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D skeletal rigging and pose evaluation run in Play",
    },
    Preview2dCapability {
        component_id: Bone2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D skeleton bone hierarchy evaluation runs in Play",
    },
    Preview2dCapability {
        component_id: MeshSkin2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D mesh skinning deformation runs in Play",
    },
    Preview2dCapability {
        component_id: CanvasGroup2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "Offscreen 2D canvas group compositing is evaluated in Play",
    },
    Preview2dCapability {
        component_id: ClipMask2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D clip mask compositing is evaluated in Play",
    },
    Preview2dCapability {
        component_id: SpriteMask2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D sprite mask rendering is evaluated in Play",
    },
    Preview2dCapability {
        component_id: SpriteMaskReceiver2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D sprite mask receiver filtering is evaluated in Play",
    },
    Preview2dCapability {
        component_id: BackBufferCopy2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D back-buffer copy effects are evaluated in Play",
    },
    Preview2dCapability {
        component_id: BackBufferSprite2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D back-buffer sprite sampling is evaluated in Play",
    },
    Preview2dCapability {
        component_id: ParallaxLayer2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D parallax camera offset is evaluated in Play",
    },
    Preview2dCapability {
        component_id: Pickable2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "Runtime 2D picking policy applies in Play; editor uses viewport selection",
    },
    Preview2dCapability {
        component_id: RenderLayers::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "Multi-camera render-layer filtering is evaluated in Play",
    },
    Preview2dCapability {
        component_id: Spline2d::COMPONENT_ID,
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D spline path evaluation is driven by runtime consumers in Play",
    },
    // External 2D gameplay/physics/camera-rig components.
    Preview2dCapability {
        component_id: "nara.RigidBody2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D rigid-body physics simulation runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.Sensor2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D physics sensor overlap queries run in Play",
    },
    Preview2dCapability {
        component_id: "nara.OneWayCollider2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "One-way platform contact filtering runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.PhysicsArea2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D physics area triggers run in Play",
    },
    Preview2dCapability {
        component_id: "nara.Velocity2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D rigid-body velocity integration runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.PhysicsMaterial2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D contact friction and restitution run in Play",
    },
    Preview2dCapability {
        component_id: "nara.Damping2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D linear and angular damping run in Play",
    },
    Preview2dCapability {
        component_id: "nara.GravityScale2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D gravity scaling runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.LockedAxes2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D physics axis locks run in Play",
    },
    Preview2dCapability {
        component_id: "nara.MassProperties2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D physics mass properties run in Play",
    },
    Preview2dCapability {
        component_id: "nara.Dominance2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D physics dominance groups run in Play",
    },
    Preview2dCapability {
        component_id: "nara.Ccd2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D continuous collision detection runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.CameraRig2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D camera rig follow and damping run in Play",
    },
    Preview2dCapability {
        component_id: "nara.VirtualCamera2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "Virtual 2D camera blending runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.CameraBrain2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D camera brain switching runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.CameraBounds2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D camera bounds clamping runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.CameraFraming2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D camera framing runs in Play",
    },
    Preview2dCapability {
        component_id: "nara.CameraShake2d",
        support: Preview2dSupportLevel::PlayOnly,
        reason: "2D camera shake runs in Play",
    },
];

/// Returns the canonical static capability manifest for the 2D editor scene preview.
#[must_use]
pub const fn preview_2d_capabilities() -> &'static [Preview2dCapability] {
    PREVIEW_2D_CAPABILITIES
}

/// Looks up one component's declared 2D editor preview support level and reason.
#[must_use]
pub fn preview_2d_capability(component_id: &str) -> Option<Preview2dCapability> {
    PREVIEW_2D_CAPABILITIES
        .iter()
        .copied()
        .find(|entry| entry.component_id == component_id)
}

fn is_2d_component_candidate(component_id: &str) -> bool {
    let Some(name) = component_id.strip_prefix("nara.") else {
        return false;
    };
    let stem = name.strip_suffix("Source").unwrap_or(name);
    stem.ends_with("2d")
}

impl Preview2dSupportReport {
    /// Classifies every authored 2D component in `document` against the 2D preview capability manifest.
    #[must_use]
    pub fn inspect_document(document: &SceneDocument) -> Self {
        let mut supported = BTreeSet::new();
        let mut overlay = BTreeSet::new();
        let mut unsupported: BTreeMap<String, (Preview2dSupportLevel, String, Vec<EntityUuid>)> =
            BTreeMap::new();

        for entity in &document.entities {
            for component_id in entity.components.keys() {
                let id = component_id.as_str();
                if let Some(capability) = preview_2d_capability(id) {
                    match capability.support {
                        Preview2dSupportLevel::Supported => {
                            supported.insert(id.to_owned());
                        }
                        Preview2dSupportLevel::OverlayOnly => {
                            overlay.insert(id.to_owned());
                        }
                        Preview2dSupportLevel::PlayOnly => {
                            unsupported
                                .entry(id.to_owned())
                                .or_insert_with(|| {
                                    (
                                        capability.support,
                                        capability.reason.to_owned(),
                                        Vec::new(),
                                    )
                                })
                                .2
                                .push(entity.id);
                        }
                    }
                } else if is_2d_component_candidate(id) {
                    unsupported
                        .entry(id.to_owned())
                        .or_insert_with(|| {
                            (
                                Preview2dSupportLevel::PlayOnly,
                                UNKNOWN_2D_REASON.to_owned(),
                                Vec::new(),
                            )
                        })
                        .2
                        .push(entity.id);
                }
            }
        }

        Self {
            supported_components: supported.into_iter().collect(),
            overlay_components: overlay.into_iter().collect(),
            unsupported: unsupported
                .into_iter()
                .map(|(component_id, (support, reason, entity_ids))| {
                    Preview2dUnsupportedEntry {
                        component_id,
                        entity_ids,
                        support,
                        reason,
                    }
                })
                .collect(),
        }
    }

    #[must_use]
    pub fn has_unsupported(&self) -> bool {
        !self.unsupported.is_empty()
    }

    /// Formats a concise human-readable summary of unsupported 2D components in the scene.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        if self.unsupported.is_empty() {
            return None;
        }
        let items: Vec<String> = self
            .unsupported
            .iter()
            .map(|entry| {
                let count = entry.entity_ids.len();
                let noun = if count == 1 { "entity" } else { "entities" };
                format!(
                    "{} ({count} {noun}: {})",
                    entry.component_id, entry.reason
                )
            })
            .collect();
        Some(format!("2D preview Play-only components: {}", items.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use nara_core::EntityUuid;
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue, Schema as _};
    use nara_render_data::{
        LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, ParticleEmitter2d,
        PointLight2d, SpotLight2d, Unlit2d,
    };
    use nara_scene::{
        authoring::{ColliderSource, SceneComponent, SceneDocument, SceneEntity, SpriteSource},
        components::TilemapSource,
        spatial::Transform2d,
    };

    use super::{
        Preview2dSupportLevel, Preview2dSupportReport, preview_2d_capabilities,
        preview_2d_capability,
    };

    fn entity_id(suffix: u16) -> EntityUuid {
        format!("80b87da8-b82a-4a5f-90d0-ab6ea378{suffix:04x}")
            .parse()
            .unwrap()
    }

    #[test]
    fn manifest_has_unique_entries_with_nonempty_reasons() {
        let mut seen = BTreeSet::new();
        for entry in preview_2d_capabilities() {
            assert!(
                seen.insert(entry.component_id),
                "duplicate capability entry for {}",
                entry.component_id
            );
            assert!(
                !entry.reason.trim().is_empty(),
                "missing reason for {}",
                entry.component_id
            );
        }
        for supported in [
            Transform2d::COMPONENT_ID,
            SpriteSource::COMPONENT_ID,
            TilemapSource::COMPONENT_ID,
            PointLight2d::COMPONENT_ID,
            SpotLight2d::COMPONENT_ID,
            LightOccluder2d::COMPONENT_ID,
            LightOccluderShape2d::COMPONENT_ID,
            LightShadow2d::COMPONENT_ID,
            Unlit2d::COMPONENT_ID,
            Lighting2d::COMPONENT_ID,
        ] {
            assert_eq!(
                preview_2d_capability(supported).map(|entry| entry.support),
                Some(Preview2dSupportLevel::Supported),
                "{supported} must be marked Supported"
            );
        }
    }

    #[test]
    fn report_distinguishes_supported_overlay_play_only_and_unknown_2d_components() {
        let mut doc =
            SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
        let mut lamp = SceneEntity::new(entity_id(1), "Lamp");
        lamp.set(&Transform2d::IDENTITY).unwrap();
        lamp.set(&SpriteSource::default()).unwrap();
        lamp.set(&PointLight2d::default()).unwrap();
        lamp.set(&SpotLight2d::default()).unwrap();
        lamp.set(&LightOccluder2d::default()).unwrap();
        lamp.set(&LightOccluderShape2d::Rect).unwrap();
        lamp.set(&LightShadow2d::default()).unwrap();
        lamp.set(&Unlit2d).unwrap();
        lamp.set(&Lighting2d::default()).unwrap();
        lamp.set(&ColliderSource::default()).unwrap();

        let mut fx = SceneEntity::new(entity_id(2), "Particles");
        fx.set(&Transform2d::IDENTITY).unwrap();
        fx.set(&ParticleEmitter2d::default()).unwrap();
        fx.components.insert(
            ComponentTypeId::new("nara.CustomEffect2d"),
            SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::Bool(true)),
        );
        // 3D components must not appear in the 2D unsupported list.
        fx.components.insert(
            ComponentTypeId::new("nara.DirectionalLight"),
            SceneComponent::known(ComponentSchemaVersion::ONE, ComponentValue::Bool(true)),
        );
        doc.entities = vec![lamp, fx];

        let report = Preview2dSupportReport::inspect_document(&doc);
        assert!(
            report
                .supported_components
                .contains(&PointLight2d::COMPONENT_ID.to_owned())
        );
        assert!(
            report
                .overlay_components
                .contains(&ColliderSource::COMPONENT_ID.to_owned())
        );
        assert!(report.has_unsupported());
        assert_eq!(report.unsupported.len(), 2);
        assert_eq!(report.unsupported[0].component_id, "nara.CustomEffect2d");
        assert_eq!(report.unsupported[0].entity_ids, vec![entity_id(2)]);
        assert_eq!(
            report.unsupported[1].component_id,
            ParticleEmitter2d::COMPONENT_ID
        );
        assert_eq!(report.unsupported[1].entity_ids, vec![entity_id(2)]);
        assert_eq!(
            report.unsupported[1].support,
            Preview2dSupportLevel::PlayOnly
        );
        let summary = report.summary().expect("unsupported summary");
        assert!(summary.contains(ParticleEmitter2d::COMPONENT_ID));
        assert!(summary.contains("nara.CustomEffect2d"));
    }
}
