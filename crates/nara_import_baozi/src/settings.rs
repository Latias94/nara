use std::{collections::BTreeMap, fmt};

use nara_asset::{AssetProductRef, ImportContext, ImportError, import_settings_serde as serde};
use serde::{Deserialize, Deserializer, de};

pub(super) const MASK_IMAGE_PROFILE_PREFIX: &str = "srgb-mask-";

/// Non-destructive model remaps stored in the `settings` field of a `.meta` sidecar.
/// The slot keys are exact and case-sensitive. `nara inspect --asset` lists them with
/// the effective product references. glTF identities that contain control characters
/// or consist only of whitespace use ordinal slot keys and retain their product UUIDs.
///
/// Use `(source: "<uuid>", product: (kind: "primary"))` for a primary target, or
/// `(source: "<uuid>", product: (kind: "subproduct", id: "<uuid>"))` for an auxiliary target.
/// Targets belong to a different asset source.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(crate = "serde", default, deny_unknown_fields)]
pub struct BaoziImportSettings {
    /// Material3d targets keyed by `material:name:<unique glTF name>`,
    /// `material:gltf:<source ordinal>`, `material:gltf:default`, `material:obj:<name>`,
    /// or `material:stl:default`. Replacing a material removes its embedded product.
    #[serde(deserialize_with = "material_overrides")]
    pub material_overrides: BTreeMap<String, AssetProductRef>,
    /// Image targets keyed by `image:<profile>:<identity>` for bindings of retained materials.
    /// Profiles are `srgb`, `linear`, `normal`, `occlusion`, and `srgb-mask-<alpha code>`
    /// (the minimum passing RGBA8 code, 0 through 255). glTF identities prefer
    /// `name:<unique image name>`, then `uri:<unique URI>`, then `gltf:<source ordinal>`.
    /// OBJ uses `obj:<resolved image path>`. Every use of that profile and identity is remapped.
    /// A masked profile without its own override uses the matching `srgb` override if present.
    /// The imported sampler and UV options are preserved. Use a target with the slot's color space.
    #[serde(deserialize_with = "texture_overrides")]
    pub texture_overrides: BTreeMap<String, AssetProductRef>,
}

impl BaoziImportSettings {
    /// Decodes and validates the sidecar settings without reading model data.
    pub fn read(ctx: &ImportContext<'_>) -> Result<Self, ImportError> {
        let settings: Self = ctx.settings()?;
        for (slot, target) in settings
            .material_overrides
            .iter()
            .chain(&settings.texture_overrides)
        {
            if target.source_id() == ctx.source_id() {
                return Err(ImportError::adapter(SameSourceOverride {
                    slot: slot.clone(),
                }));
            }
        }
        Ok(settings)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("override slot {slot:?} must target a product from another asset source")]
struct SameSourceOverride {
    slot: String,
}

fn material_overrides<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, AssetProductRef>, D::Error> {
    deserialize_overrides(deserializer, "material", |slot| {
        let Some(identity) = slot.strip_prefix("material:") else {
            return false;
        };
        match identity.split_once(':') {
            Some(("name" | "obj", name)) => is_slot_label(name),
            Some(("gltf", index)) => index == "default" || is_ordinal(index),
            Some(("stl", "default")) => true,
            _ => false,
        }
    })
}

fn texture_overrides<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, AssetProductRef>, D::Error> {
    deserialize_overrides(deserializer, "texture", |slot| {
        let mut components = slot.splitn(4, ':');
        if components.next() != Some("image") || !components.next().is_some_and(is_image_profile) {
            return false;
        }
        match (components.next(), components.next()) {
            (Some("name" | "uri" | "obj"), Some(name)) => is_slot_label(name),
            (Some("gltf"), Some(index)) => is_ordinal(index),
            _ => false,
        }
    })
}

fn is_image_profile(profile: &str) -> bool {
    matches!(profile, "srgb" | "linear" | "normal" | "occlusion")
        || profile
            .strip_prefix(MASK_IMAGE_PROFILE_PREFIX)
            .is_some_and(|code| {
                code.parse::<u8>()
                    .is_ok_and(|cutoff| cutoff.to_string() == code)
            })
}

pub(super) fn is_slot_label(label: &str) -> bool {
    !label.trim().is_empty() && !label.chars().any(char::is_control)
}

fn is_ordinal(value: &str) -> bool {
    value
        .parse::<u32>()
        .is_ok_and(|ordinal| ordinal.to_string() == value)
}

fn deserialize_overrides<'de, D: Deserializer<'de>>(
    deserializer: D,
    kind: &'static str,
    valid_slot: fn(&str) -> bool,
) -> Result<BTreeMap<String, AssetProductRef>, D::Error> {
    struct Overrides {
        kind: &'static str,
        valid_slot: fn(&str) -> bool,
    }

    impl<'de> de::Visitor<'de> for Overrides {
        type Value = BTreeMap<String, AssetProductRef>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "a map from {} slots to asset product references",
                self.kind
            )
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut overrides = BTreeMap::new();
            while let Some(slot) = map.next_key::<String>()? {
                if !(self.valid_slot)(&slot) {
                    return Err(de::Error::custom(format!(
                        "invalid {} override slot {slot:?}",
                        self.kind
                    )));
                }
                match overrides.entry(slot) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(map.next_value()?);
                    }
                    std::collections::btree_map::Entry::Occupied(entry) => {
                        return Err(de::Error::custom(format!(
                            "duplicate {} override slot {:?}",
                            self.kind,
                            entry.key()
                        )));
                    }
                }
            }
            Ok(overrides)
        }
    }

    deserializer.deserialize_map(Overrides { kind, valid_slot })
}
