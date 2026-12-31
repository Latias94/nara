//! Configurable visibility and gameplay semantic lowering for external 2D tile maps.

use std::fmt;

use nara_asset::{AssetMeta, ImportError};
use serde::{Deserialize, Serialize};

/// Controls how hidden Tiled and LDtk layers and objects are handled during scene lowering.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HiddenLayerPolicy {
    /// Preserve hidden layers and objects in the cooked scene with `Visibility::Hidden`.
    #[default]
    PreserveHidden,
    /// Omit hidden layers and objects from the cooked scene.
    Skip,
}

/// Controls whether non-visual map semantics (objects, entities, IntGrid) are lowered
/// and how unmapped items are reported.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemanticImportMode {
    /// Emit visual tile layers only while counting and reporting all unmapped semantic items.
    #[default]
    VisualOnly,
    /// Lower configured semantic items and record any remaining unmapped items in the report.
    Permissive,
    /// Lower configured semantic items and fail Cook when any required semantic item is unmapped.
    Strict,
}

/// Target semantic role for a matched Tiled object or LDtk entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemanticRole {
    /// Emit a named transform marker tagged with `"spawn"`.
    Spawn,
    /// Emit a named collider volume tagged with `"trigger"` and `"sensor"`.
    Trigger,
    /// Emit a named solid collider volume tagged with `"blocker"` and `"solid"`.
    Blocker,
    /// Explicitly acknowledge and drop the item so strict mode does not reject it.
    Ignore,
}

/// Maps a Tiled object class/type or LDtk entity identifier to a gameplay semantic role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapSemanticRule {
    /// Matched against Tiled `class` (falling back to `type`) or LDtk entity `__identifier`.
    pub match_type: String,
    /// Optional source layer name/identifier filter. When `None`, matches any layer.
    #[serde(default)]
    pub layer: Option<String>,
    pub role: SemanticRole,
    /// Additional gameplay tags appended to the entity's `Tags` component.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl MapSemanticRule {
    #[must_use]
    pub fn new(match_type: impl Into<String>, role: SemanticRole) -> Self {
        Self {
            match_type: match_type.into(),
            layer: None,
            role,
            tags: Vec::new(),
        }
    }

    #[must_use]
    pub fn in_layer(mut self, layer: impl Into<String>) -> Self {
        self.layer = Some(layer.into());
        self
    }

    #[must_use]
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    #[must_use]
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags.extend(tags.into_iter().map(Into::into));
        self
    }
}

/// Configures visibility handling and semantic object/entity/IntGrid mapping for Tiled and LDtk.
///
/// `Default` uses [`SemanticImportMode::VisualOnly`] with [`HiddenLayerPolicy::PreserveHidden`],
/// preserving visual-only Cook output while recording exact unmapped counts and diagnostics.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MapImportSemanticConfig {
    pub mode: SemanticImportMode,
    pub hidden_layers: HiddenLayerPolicy,
    pub rules: Vec<MapSemanticRule>,
    /// Non-zero LDtk IntGrid values lowered into merged solid `ColliderSource` blockers
    /// when `mode` is not [`SemanticImportMode::VisualOnly`].
    pub intgrid_solid_values: Vec<i32>,
    /// Non-zero LDtk IntGrid values explicitly acknowledged as non-solid in strict mode.
    pub intgrid_ignored_values: Vec<i32>,
    /// Optional relative paths to companion tileset surface maps (`normal_map`,
    /// `specular_roughness_map`, `mask_map`). Overrides source-embedded map properties per slot.
    pub maps: super::TilesetCompanionMapPaths,
}

impl MapImportSemanticConfig {
    #[must_use]
    pub fn visual_only() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn permissive() -> Self {
        Self {
            mode: SemanticImportMode::Permissive,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn strict() -> Self {
        Self {
            mode: SemanticImportMode::Strict,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn with_mode(mut self, mode: SemanticImportMode) -> Self {
        self.mode = mode;
        self
    }

    #[must_use]
    pub const fn with_hidden_layers(mut self, hidden_layers: HiddenLayerPolicy) -> Self {
        self.hidden_layers = hidden_layers;
        self
    }

    #[must_use]
    pub fn with_rule(mut self, rule: MapSemanticRule) -> Self {
        self.rules.push(rule);
        self
    }

    #[must_use]
    pub fn with_intgrid_solid_values(mut self, values: impl IntoIterator<Item = i32>) -> Self {
        self.intgrid_solid_values.extend(values);
        self
    }

    #[must_use]
    pub fn with_intgrid_ignored_values(mut self, values: impl IntoIterator<Item = i32>) -> Self {
        self.intgrid_ignored_values.extend(values);
        self
    }

    #[must_use]
    pub fn with_maps(mut self, maps: super::TilesetCompanionMapPaths) -> Self {
        self.maps = maps;
        self
    }

    /// Reads semantic map import settings from an asset `.meta` sidecar.
    ///
    /// Sidecars with default `settings: ()` decode to [`Self::default`].
    pub fn from_meta(meta: &AssetMeta) -> Result<Self, ImportError> {
        if meta.settings::<()>().is_ok() {
            return Ok(Self::default());
        }
        let config = meta.settings::<Self>().map_err(ImportError::adapter)?;
        config.maps.validate().map_err(ImportError::adapter)?;
        Ok(config)
    }

    /// Resolves the highest-precedence rule for `(layer_name, item_type)`.
    /// Layer-scoped rules take precedence over global rules.
    #[must_use]
    pub fn match_rule(&self, layer_name: &str, item_type: &str) -> Option<&MapSemanticRule> {
        self.match_rule_in_layers(&[layer_name], item_type)
    }

    pub(super) fn match_rule_in_layers(
        &self,
        layers: &[&str],
        item_type: &str,
    ) -> Option<&MapSemanticRule> {
        layers
            .iter()
            .copied()
            .map(Some)
            .chain([None])
            .find_map(|layer| {
                self.rules
                    .iter()
                    .find(|rule| rule.layer.as_deref() == layer && rule.match_type == item_type)
            })
    }
}

/// Kind of non-visual map item that was not lowered into a scene entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnmappedSemanticKind {
    TiledObject,
    LdtkEntity,
    LdtkIntGridValue,
}

impl fmt::Display for UnmappedSemanticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TiledObject => "Tiled object",
            Self::LdtkEntity => "LDtk entity",
            Self::LdtkIntGridValue => "LDtk IntGrid value",
        })
    }
}

/// Reason a semantic map item was recorded as unmapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnmappedSemanticReason {
    /// Import ran in `VisualOnly` mode, so non-visual semantic items were counted and skipped.
    VisualOnlyMode,
    /// No configured semantic rule or IntGrid mapping matched this item.
    NoMatchingRule,
    /// The item matched `Trigger` or `Blocker`, but lacked positive width and height.
    MissingColliderGeometry,
}

impl fmt::Display for UnmappedSemanticReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::VisualOnlyMode => "skipped in visual-only mode",
            Self::NoMatchingRule => "no matching semantic rule",
            Self::MissingColliderGeometry => "missing positive collider width/height",
        })
    }
}

/// One unmapped semantic item recorded during map lowering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmappedSemanticItem {
    pub kind: UnmappedSemanticKind,
    pub layer_name: String,
    pub layer_id: String,
    pub item_id: Option<String>,
    pub item_name: String,
    pub item_type: String,
    pub reason: UnmappedSemanticReason,
}

impl fmt::Display for UnmappedSemanticItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} '{}' (type='{}', id={}) in layer '{}' (id={}): {}",
            self.kind,
            self.item_name,
            self.item_type,
            self.item_id.as_deref().unwrap_or("<missing>"),
            self.layer_name,
            self.layer_id,
            self.reason,
        )
    }
}

/// Summary of visual layers, lowered semantic entities, hidden items, and unmapped items.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapImportSemanticReport {
    /// Logical visual tile layers emitted into the cooked scene, including preserved hidden layers.
    pub visual_layers: usize,
    /// Subset of `visual_layers` emitted with `Visibility::Hidden`.
    pub hidden_visual_layers: usize,
    /// Hidden layers omitted under [`HiddenLayerPolicy::Skip`].
    pub skipped_hidden_layers: usize,
    /// Spawn marker entities emitted into the cooked scene.
    pub spawns: usize,
    /// Trigger sensor collider entities emitted into the cooked scene.
    pub triggers: usize,
    /// Total solid blocker collider entities emitted (including `intgrid_blockers`).
    pub blockers: usize,
    /// Subset of `blockers` produced from merged LDtk IntGrid solid spans.
    pub intgrid_blockers: usize,
    /// Items explicitly acknowledged via [`SemanticRole::Ignore`] or `intgrid_ignored_values`.
    pub ignored_items: usize,
    /// Individual hidden objects/entities omitted under [`HiddenLayerPolicy::Skip`].
    pub skipped_hidden_items: usize,
    /// Unmapped items with source layer/id/type/reason diagnostics.
    pub unmapped: Vec<UnmappedSemanticItem>,
}

impl MapImportSemanticReport {
    #[must_use]
    pub fn unmapped_count(&self) -> usize {
        self.unmapped.len()
    }

    #[must_use]
    pub fn has_unmapped(&self) -> bool {
        !self.unmapped.is_empty()
    }
}

impl fmt::Display for MapImportSemanticReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "visual_layers={}, spawns={}, triggers={}, blockers={} (intgrid={}), unmapped={}",
            self.visual_layers,
            self.spawns,
            self.triggers,
            self.blockers,
            self.intgrid_blockers,
            self.unmapped.len(),
        )?;
        if !self.unmapped.is_empty() {
            f.write_str(" [")?;
            for (index, item) in self.unmapped.iter().enumerate() {
                if index > 0 {
                    f.write_str("; ")?;
                }
                write!(f, "{item}")?;
            }
            f.write_str("]")?;
        }
        Ok(())
    }
}
