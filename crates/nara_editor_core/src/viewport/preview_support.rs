//! Structured 2D editor viewport capability manifest and scene support reporting.
//!
//! Keeps unsupported 2D authored components visible with explicit reasons instead of
//! silently vanishing in the static 2D scene preview.

use std::collections::{BTreeMap, BTreeSet};

use nara_core::EntityUuid;
use nara_reflect::Schema as _;
use nara_render_data::{
    BackBufferCopy2d, BackBufferSprite2d, Bone2d, CanvasGroup2d, ClipMask2d, DirectionalLight2d,
    Emissive2d, GpuParticleEmitter2d, LightInfluence2d, LightOccluder2d, LightOccluderOptions2d,
    LightOccluderShape2d, LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d,
    Lighting2d, LightingRaster2d, LocalLightOptics2d, Mesh2dSource, MeshSkin2d, MultiMesh2d,
    ParallaxLayer2d, ParticleEmitter2d, Pickable2d, PointLight2d, RenderLayers, Skeleton2d,
    SpotLight2d, SpriteMask2d, SpriteMaskReceiver2d, TilemapOccluderSource2d, Trail2d, Unlit2d,
};
use nara_scene::{
    authoring::{ColliderSource, SceneDocument, SpriteSource},
    components::{AnimationSource, CameraSource, Spline2d, SpriteAnimatorSource, TilemapSource},
    spatial::{RenderOrder2d, Transform, Visibility},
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

// Both manifests include the same Play-only camera and atmosphere components.
macro_rules! preview_table {
    ($cap:ident, $level:ident,
        $($support:ident => $entries:tt,)*
        @camera_and_atmosphere,
        $($tail:ident => $extra:tt,)*
    ) => {
        super::preview_support::preview_table!(@entries $cap, $level,
            $($support => $entries,)*
            PlayOnly => [
                "nara.CameraFollow" => "Camera follow runs in Play",
                "nara.CameraFraming" => "Group framing runs in Play",
                "nara.CameraConfiner" => "Camera confinement runs in Play",
                "nara.CameraShake" => "Camera shake runs in Play",
                "nara.VirtualCamera" => "Virtual camera blending runs in Play",
                "nara.CameraBrain" => "Camera switching runs in Play",
                "nara.CameraLens" => "Lens control runs in Play",
                "nara.TelephotoRig" => "Telephoto framing runs in Play",
                "nara.AtmosphereVolume" => "Atmosphere weighting runs in Play",
                "nara.AtmosphereSettings" => "Atmosphere blending runs in Play",
            ],
            $($tail => $extra,)*
        )
    };
    (@entries $cap:ident, $level:ident, $($support:ident => [$($id:expr => $reason:expr),* $(,)?]),* $(,)?) => {
        &[$($($cap {
            component_id: $id,
            support: $level::$support,
            reason: $reason,
        },)*)*]
    };
}
pub(super) use preview_table;

const PREVIEW_2D_CAPABILITIES: &[Preview2dCapability] = preview_table! {
    Preview2dCapability, Preview2dSupportLevel,
    Supported => [
        Transform::COMPONENT_ID => "Unified local transform projected into preview world space",
        RenderOrder2d::COMPONENT_ID => "Painter order accumulated independently of geometric depth",
        Visibility::COMPONENT_ID => "Hierarchy visibility propagated into the 2D preview",
        SpriteSource::COMPONENT_ID => "Hydrated to preview Sprite with orientation, nine-slice, blend mode, normal map/scale, and 2D material",
        TilemapSource::COMPONENT_ID => "Hydrated to preview Tilemap across native .tileset.ron, Tiled, and LDtk tileset products",
        PointLight2d::COMPONENT_ID => "Installed as a live 2D point light in the preview lighting pass",
        SpotLight2d::COMPONENT_ID => "Installed as a live 2D spot light in the preview lighting pass",
        DirectionalLight2d::COMPONENT_ID => "Installed as a live 2D directional light in the preview lighting pass",
        LightOccluder2d::COMPONENT_ID => "Installed as a live 2D shadow occluder in the preview lighting pass",
        LightOccluderShape2d::COMPONENT_ID => "Installed as a live 2D rectangle or polygon shadow occluder shape",
        LightShadow2d::COMPONENT_ID => "Installed as live 2D light shadow settings",
        LightInfluence2d::COMPONENT_ID => "Synced as live 2D light masks, Z range, blend mode, and order",
        LightReceiver2d::COMPONENT_ID => "Synced as live 2D receiver masks, shadow reception, and height",
        LightOccluderOptions2d::COMPONENT_ID => "Synced as live 2D caster masks, owner exclusion, contour trim, and height",
        LocalLightOptics2d::COMPONENT_ID => "Synced as live 2D light height, falloff, and product-backed cookie texture",
        LightSurface2d::COMPONENT_ID => "Synced as live 2D normal, specular/roughness, and mask surface inputs",
        Emissive2d::COMPONENT_ID => "Synced as live HDR 2D emission independently of unlit base color",
        LightTransmittance2d::COMPONENT_ID => "Synced as live 2D caster opacity and colored light transmission",
        LightingRaster2d::COMPONENT_ID => "Applies snap and MSAA from the first visible active scene camera, ordered by camera order and UUID",
        TilemapOccluderSource2d::COMPONENT_ID => "Hydrated to cached runtime TilemapOccluder2d contours from solid tileset collision definitions",
        Unlit2d::COMPONENT_ID => "Installed as a live unlit marker exempting the entity from 2D illumination",
        Lighting2d::COMPONENT_ID => "Synced as ambient 2D illumination onto the 2D preview camera",
    ],
    OverlayOnly => [
        ColliderSource::COMPONENT_ID => "Drawn as a 2D collider wireframe overlay; physics simulation runs in Play",
        AnimationSource::COMPONENT_ID => "Scrubbed through the Animation timeline preview; runtime playback runs in Play",
    ],
    PlayOnly => [
        CameraSource::COMPONENT_ID => "2D preview uses the editor viewport camera; runtime camera routing runs in Play",
        SpriteAnimatorSource::COMPONENT_ID => "Flipbook clip playback is not ticked in the static 2D scene viewport; preview in Flipbook editor or Play",
        ParticleEmitter2d::COMPONENT_ID => "CPU 2D particle simulation is paused in the static 2D viewport; runs in Play",
        GpuParticleEmitter2d::COMPONENT_ID => "GPU 2D particle simulation is paused in the static 2D viewport; runs in Play",
        Trail2d::COMPONENT_ID => "2D motion trails require continuous runtime motion; runs in Play",
        Mesh2dSource::COMPONENT_ID => "Custom 2D mesh hydration is not wired in the static 2D scene viewport; runs in Play",
        MultiMesh2d::COMPONENT_ID => "MultiMesh2d instancing is driven by runtime game code; runs in Play",
        Skeleton2d::COMPONENT_ID => "2D skeletal rigging and pose evaluation run in Play",
        Bone2d::COMPONENT_ID => "2D skeleton bone hierarchy evaluation runs in Play",
        MeshSkin2d::COMPONENT_ID => "2D mesh skinning deformation runs in Play",
        CanvasGroup2d::COMPONENT_ID => "Offscreen 2D canvas group compositing is evaluated in Play",
        ClipMask2d::COMPONENT_ID => "2D clip mask compositing is evaluated in Play",
        SpriteMask2d::COMPONENT_ID => "2D sprite mask rendering is evaluated in Play",
        SpriteMaskReceiver2d::COMPONENT_ID => "2D sprite mask receiver filtering is evaluated in Play",
        BackBufferCopy2d::COMPONENT_ID => "2D back-buffer copy effects are evaluated in Play",
        BackBufferSprite2d::COMPONENT_ID => "2D back-buffer sprite sampling is evaluated in Play",
        ParallaxLayer2d::COMPONENT_ID => "2D parallax camera offset is evaluated in Play",
        Pickable2d::COMPONENT_ID => "Runtime 2D picking policy applies in Play; editor uses viewport selection",
        RenderLayers::COMPONENT_ID => "Multi-camera render-layer filtering is evaluated in Play",
        Spline2d::COMPONENT_ID => "2D spline path evaluation is driven by runtime consumers in Play",
        "nara.RigidBody2d" => "2D rigid-body physics simulation runs in Play",
        "nara.Sensor2d" => "2D physics sensor overlap queries run in Play",
        "nara.OneWayCollider2d" => "One-way platform contact filtering runs in Play",
        "nara.PhysicsArea2d" => "2D physics area triggers run in Play",
        "nara.Velocity2d" => "2D rigid-body velocity integration runs in Play",
        "nara.PhysicsMaterial" => "Contact friction and restitution run in Play",
        "nara.Damping2d" => "2D linear and angular damping run in Play",
        "nara.GravityScale2d" => "2D gravity scaling runs in Play",
        "nara.LockedAxes2d" => "2D physics axis locks run in Play",
        "nara.MassProperties2d" => "2D physics mass properties run in Play",
        "nara.Dominance2d" => "2D physics dominance groups run in Play",
        "nara.Ccd2d" => "2D continuous collision detection runs in Play",
    ],
    @camera_and_atmosphere,
};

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
                if id == CameraSource::COMPONENT_ID
                    && entity
                        .typed::<CameraSource>()
                        .ok()
                        .flatten()
                        .is_some_and(|c| c.pipeline == nara_scene::components::CameraKind::Pbr3d)
                {
                    continue;
                }
                let play_only = match preview_2d_capability(id) {
                    Some(cap) => match cap.support {
                        Preview2dSupportLevel::Supported => {
                            supported.insert(id.to_owned());
                            None
                        }
                        Preview2dSupportLevel::OverlayOnly => {
                            overlay.insert(id.to_owned());
                            None
                        }
                        Preview2dSupportLevel::PlayOnly => Some((cap.support, cap.reason)),
                    },
                    None if is_2d_component_candidate(id) => {
                        Some((Preview2dSupportLevel::PlayOnly, UNKNOWN_2D_REASON))
                    }
                    None => None,
                };
                if let Some((support, reason)) = play_only {
                    unsupported
                        .entry(id.to_owned())
                        .or_insert_with(|| (support, reason.to_owned(), Vec::new()))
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
                .map(
                    |(component_id, (support, reason, entity_ids))| Preview2dUnsupportedEntry {
                        component_id,
                        entity_ids,
                        support,
                        reason,
                    },
                )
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
                format!("{} ({count} {noun}: {})", entry.component_id, entry.reason)
            })
            .collect();
        Some(format!(
            "2D preview Play-only components: {}",
            items.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use nara_core::EntityUuid;
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue, Schema as _};
    use nara_render_data::{
        DirectionalLight2d, Emissive2d, LightInfluence2d, LightOccluder2d, LightOccluderOptions2d,
        LightOccluderShape2d, LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d,
        Lighting2d, LightingRaster2d, LocalLightOptics2d, ParticleEmitter2d, PointLight2d,
        SpotLight2d, TilemapOccluderSource2d, Unlit2d,
    };
    use nara_scene::{
        authoring::{ColliderSource, SceneComponent, SceneDocument, SceneEntity, SpriteSource},
        components::TilemapSource,
        spatial::{RenderOrder2d, Transform},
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
            Transform::COMPONENT_ID,
            RenderOrder2d::COMPONENT_ID,
            SpriteSource::COMPONENT_ID,
            TilemapSource::COMPONENT_ID,
            PointLight2d::COMPONENT_ID,
            SpotLight2d::COMPONENT_ID,
            DirectionalLight2d::COMPONENT_ID,
            LightOccluder2d::COMPONENT_ID,
            LightOccluderShape2d::COMPONENT_ID,
            LightShadow2d::COMPONENT_ID,
            LightInfluence2d::COMPONENT_ID,
            LightReceiver2d::COMPONENT_ID,
            LightOccluderOptions2d::COMPONENT_ID,
            LocalLightOptics2d::COMPONENT_ID,
            LightSurface2d::COMPONENT_ID,
            Emissive2d::COMPONENT_ID,
            LightTransmittance2d::COMPONENT_ID,
            LightingRaster2d::COMPONENT_ID,
            TilemapOccluderSource2d::COMPONENT_ID,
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
        let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
        let mut lamp = SceneEntity::new(entity_id(1), "Lamp");
        lamp.set(&Transform::IDENTITY).unwrap();
        lamp.set(&SpriteSource::default()).unwrap();
        lamp.set(&PointLight2d::default()).unwrap();
        lamp.set(&SpotLight2d::default()).unwrap();
        lamp.set(&DirectionalLight2d::default()).unwrap();
        lamp.set(&LightOccluder2d::default()).unwrap();
        lamp.set(&LightOccluderShape2d::Rect).unwrap();
        lamp.set(&LightShadow2d::default()).unwrap();
        lamp.set(&LightInfluence2d::default()).unwrap();
        lamp.set(&LightReceiver2d::default()).unwrap();
        lamp.set(&LightOccluderOptions2d::default()).unwrap();
        lamp.set(&LocalLightOptics2d::default()).unwrap();
        lamp.set(&LightSurface2d::default()).unwrap();
        lamp.set(&Emissive2d::default()).unwrap();
        lamp.set(&LightTransmittance2d::default()).unwrap();
        lamp.set(&LightingRaster2d::default()).unwrap();
        lamp.set(&TilemapOccluderSource2d::default()).unwrap();
        lamp.set(&Unlit2d).unwrap();
        lamp.set(&Lighting2d::default()).unwrap();
        lamp.set(&ColliderSource::default()).unwrap();

        let mut fx = SceneEntity::new(entity_id(2), "Particles");
        fx.set(&Transform::IDENTITY).unwrap();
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
