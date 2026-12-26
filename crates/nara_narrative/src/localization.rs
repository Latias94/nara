//! Localization placeholder, argument, boolean, and plural validation for narrative assets.
//!
//! ## Deterministic Boolean Formatting (`NarrativeValue::Bool -> LocArg`)
//! `nara_content::loc::LocArg` represents strings and integers. `NarrativeValue::Bool` is mapped
//! deterministically via [`NarrativeBoolFormat`]:
//! - [`NarrativeBoolFormat::Literal`] (default): `Bool(true) -> LocArg::Str("true")`,
//!   `Bool(false) -> LocArg::Str("false")`.
//! - [`NarrativeBoolFormat::LocalizedKeys`]: resolves `true_key` and `false_key` from the target
//!   catalog/localization table (and validates that both keys exist and take zero placeholders).

use std::collections::{BTreeMap, BTreeSet};

use nara_content::loc::{
    LocArg, LocaleId, Localization, LocalizationCatalog, PluralCategory, TemplateValidationError,
};
use thiserror::Error;

use crate::{
    blackboard::NarrativeValue,
    dialogue::{DialogueGraphAsset, DialogueNodeKind, DialogueStepOutcome, NarrativeArgSource},
    quest::QuestCatalogAsset,
};

/// Canonical literal text emitted for `NarrativeValue::Bool(true)` under [`NarrativeBoolFormat::Literal`].
pub const BOOL_TRUE_TEXT: &str = "true";

/// Canonical literal text emitted for `NarrativeValue::Bool(false)` under [`NarrativeBoolFormat::Literal`].
pub const BOOL_FALSE_TEXT: &str = "false";

/// Deterministic strategy converting [`NarrativeValue::Bool`] into [`LocArg`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NarrativeBoolFormat {
    /// Formats `true` as `"true"` and `false` as `"false"`.
    #[default]
    Literal,
    /// Looks up localized text for `true` and `false` via explicit catalog keys.
    LocalizedKeys { true_key: String, false_key: String },
}

/// Classification of one localization validation diagnostic on a dialogue graph or quest catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarrativeLocIssueKind {
    MissingKey {
        locale: LocaleId,
        key: String,
    },
    MissingPluralCount {
        locale: LocaleId,
        key: String,
    },
    PlaceholderMismatch {
        locale: LocaleId,
        key: String,
        category: Option<PluralCategory>,
        missing: BTreeSet<String>,
        unexpected: BTreeSet<String>,
    },
    InvalidBoolKey {
        locale: LocaleId,
        key: String,
        reason: String,
    },
    FormatError {
        locale: LocaleId,
        key: String,
        message: String,
    },
}

/// One structured diagnostic pinpointing a localization mismatch inside a narrative asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrativeLocDiagnostic {
    /// Human-readable stable path such as `"dialogue:intro/node:greet/text"`.
    pub owner: String,
    pub kind: NarrativeLocIssueKind,
}

/// Aggregated validation report produced for a dialogue graph or quest catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NarrativeLocReport {
    pub diagnostics: Vec<NarrativeLocDiagnostic>,
}

impl NarrativeLocReport {
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.diagnostics.is_empty()
    }

    fn push_template_error(&mut self, owner: &str, err: TemplateValidationError) {
        let kind = match err {
            TemplateValidationError::MissingKey { locale, key } => {
                NarrativeLocIssueKind::MissingKey { locale, key }
            }
            TemplateValidationError::MissingPluralCount { locale, key } => {
                NarrativeLocIssueKind::MissingPluralCount { locale, key }
            }
            TemplateValidationError::PlaceholderMismatch {
                locale,
                key,
                category,
                missing,
                unexpected,
            } => NarrativeLocIssueKind::PlaceholderMismatch {
                locale,
                key,
                category,
                missing,
                unexpected,
            },
            TemplateValidationError::Format {
                locale,
                key,
                source,
                ..
            } => NarrativeLocIssueKind::FormatError {
                locale,
                key,
                message: source.to_string(),
            },
            other => NarrativeLocIssueKind::FormatError {
                locale: LocaleId::default(),
                key: String::new(),
                message: other.to_string(),
            },
        };
        self.diagnostics.push(NarrativeLocDiagnostic {
            owner: owner.to_owned(),
            kind,
        });
    }
}

/// Error returned when formatting a runtime [`DialogueStepOutcome`] against a [`Localization`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeLocError {
    #[error("bool formatting key '{key}' failed in locale '{locale}': {message}")]
    InvalidBoolKey {
        locale: LocaleId,
        key: String,
        message: String,
    },
    #[error(transparent)]
    Template(#[from] TemplateValidationError),
}

/// Formatted choice text ready for presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedChoiceOption {
    pub choice_id: String,
    pub text: String,
}

/// Formatted output of a [`DialogueStepOutcome::Line`] or [`DialogueStepOutcome::Choices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormattedDialogueOutput {
    Line {
        node_id: String,
        speaker: Option<String>,
        text: String,
    },
    Choices {
        node_id: String,
        prompt: Option<String>,
        options: Vec<FormattedChoiceOption>,
    },
}

struct ResolvedBoolLabels {
    true_text: String,
    false_text: String,
}

fn template_error_locale(err: &TemplateValidationError, fallback: &LocaleId) -> LocaleId {
    match err {
        TemplateValidationError::MissingKey { locale, .. }
        | TemplateValidationError::MissingPluralCount { locale, .. }
        | TemplateValidationError::PlaceholderMismatch { locale, .. }
        | TemplateValidationError::Format { locale, .. } => locale.clone(),
        _ => fallback.clone(),
    }
}

impl ResolvedBoolLabels {
    fn literal() -> Self {
        Self {
            true_text: BOOL_TRUE_TEXT.to_owned(),
            false_text: BOOL_FALSE_TEXT.to_owned(),
        }
    }

    fn validate_from_localization(
        localization: &Localization,
        format: &NarrativeBoolFormat,
        report: &mut NarrativeLocReport,
    ) -> Self {
        match format {
            NarrativeBoolFormat::Literal => Self::literal(),
            NarrativeBoolFormat::LocalizedKeys {
                true_key,
                false_key,
            } => {
                let true_text = match localization.validate_template_call(true_key, &[], None) {
                    Ok((_, text)) => text,
                    Err(err) => {
                        report.diagnostics.push(NarrativeLocDiagnostic {
                            owner: "bool_format/true_key".to_owned(),
                            kind: NarrativeLocIssueKind::InvalidBoolKey {
                                locale: template_error_locale(&err, localization.active_locale()),
                                key: true_key.clone(),
                                reason: err.to_string(),
                            },
                        });
                        BOOL_TRUE_TEXT.to_owned()
                    }
                };
                let false_text = match localization.validate_template_call(false_key, &[], None) {
                    Ok((_, text)) => text,
                    Err(err) => {
                        report.diagnostics.push(NarrativeLocDiagnostic {
                            owner: "bool_format/false_key".to_owned(),
                            kind: NarrativeLocIssueKind::InvalidBoolKey {
                                locale: template_error_locale(&err, localization.active_locale()),
                                key: false_key.clone(),
                                reason: err.to_string(),
                            },
                        });
                        BOOL_FALSE_TEXT.to_owned()
                    }
                };
                Self {
                    true_text,
                    false_text,
                }
            }
        }
    }

    fn from_localization(
        localization: &Localization,
        format: &NarrativeBoolFormat,
    ) -> Result<Self, NarrativeLocError> {
        match format {
            NarrativeBoolFormat::Literal => Ok(Self::literal()),
            NarrativeBoolFormat::LocalizedKeys {
                true_key,
                false_key,
            } => {
                let (_, true_text) = localization
                    .validate_template_call(true_key, &[], None)
                    .map_err(|err| NarrativeLocError::InvalidBoolKey {
                        locale: template_error_locale(&err, localization.active_locale()),
                        key: true_key.clone(),
                        message: err.to_string(),
                    })?;
                let (_, false_text) = localization
                    .validate_template_call(false_key, &[], None)
                    .map_err(|err| NarrativeLocError::InvalidBoolKey {
                        locale: template_error_locale(&err, localization.active_locale()),
                        key: false_key.clone(),
                        message: err.to_string(),
                    })?;
                Ok(Self {
                    true_text,
                    false_text,
                })
            }
        }
    }

    fn map_value<'a>(&'a self, value: &'a NarrativeValue) -> LocArg<'a> {
        match value {
            NarrativeValue::Bool(true) => LocArg::Str(self.true_text.as_str()),
            NarrativeValue::Bool(false) => LocArg::Str(self.false_text.as_str()),
            NarrativeValue::Int(v) => LocArg::Int(*v),
            NarrativeValue::Text(v) => LocArg::Str(v.as_str()),
        }
    }
}

/// Converts a single [`NarrativeValue`] into a [`LocArg`] using [`NarrativeBoolFormat::Literal`].
#[must_use]
pub fn narrative_value_to_loc_arg(value: &NarrativeValue) -> LocArg<'_> {
    match value {
        NarrativeValue::Bool(true) => LocArg::Str(BOOL_TRUE_TEXT),
        NarrativeValue::Bool(false) => LocArg::Str(BOOL_FALSE_TEXT),
        NarrativeValue::Int(v) => LocArg::Int(*v),
        NarrativeValue::Text(v) => LocArg::Str(v.as_str()),
    }
}

enum ValidationTarget<'a> {
    Catalog(&'a LocalizationCatalog),
    Localization(&'a Localization),
}

impl ValidationTarget<'_> {
    fn validate_entry(
        &self,
        owner: &str,
        key: &str,
        args: &[(String, NarrativeArgSource)],
        plural_count: Option<&NarrativeArgSource>,
        bools: &ResolvedBoolLabels,
        report: &mut NarrativeLocReport,
    ) {
        let arg_names: Vec<&str> = args.iter().map(|(name, _)| name.as_str()).collect();
        let has_plural = plural_count.is_some();

        // 1. Validate key existence, plural contract, and ALL plural forms' placeholder signatures.
        let sig_result = match self {
            Self::Catalog(catalog) => catalog.validate_key_signature(key, &arg_names, has_plural),
            Self::Localization(loc) => loc
                .validate_key_signature(key, &arg_names, has_plural)
                .map(|_| ()),
        };
        if let Err(errors) = sig_result {
            for err in errors {
                report.push_template_error(owner, err);
            }
            return;
        }

        // 2. Sample-render with concrete literal values (and placeholder sample strings for
        //    blackboard keys) to enforce output length budgets and Bool->LocArg formatting.
        let sample_values: Vec<(String, NarrativeValue)> = args
            .iter()
            .map(|(name, source)| {
                let val = match source {
                    NarrativeArgSource::Literal(v) => v.clone(),
                    NarrativeArgSource::BlackboardKey(_) => NarrativeValue::Int(0),
                };
                (name.clone(), val)
            })
            .collect();
        let loc_args: Vec<(&str, LocArg<'_>)> = sample_values
            .iter()
            .map(|(name, val)| (name.as_str(), bools.map_value(val)))
            .collect();
        let sample_count = match plural_count {
            None => None,
            Some(NarrativeArgSource::Literal(NarrativeValue::Int(n))) => Some(*n),
            Some(NarrativeArgSource::BlackboardKey(_)) => Some(2),
            Some(NarrativeArgSource::Literal(other)) => {
                let locale = match self {
                    Self::Catalog(catalog) => catalog.locale().clone(),
                    Self::Localization(loc) => loc.active_locale().clone(),
                };
                report.diagnostics.push(NarrativeLocDiagnostic {
                    owner: owner.to_owned(),
                    kind: NarrativeLocIssueKind::FormatError {
                        locale,
                        key: key.to_owned(),
                        message: format!(
                            "plural_count literal must be Int, found {}",
                            other.kind_name()
                        ),
                    },
                });
                return;
            }
        };
        let call_result = match self {
            Self::Catalog(catalog) => catalog
                .validate_template_call(key, &loc_args, sample_count)
                .map(|_| ()),
            Self::Localization(loc) => loc
                .validate_template_call(key, &loc_args, sample_count)
                .map(|_| ()),
        };
        if let Err(err) = call_result {
            report.push_template_error(owner, err);
        }
    }
}

/// Validates every speaker, line, choice prompt, and choice option key/placeholder/plural contract
/// in `graph` directly against `catalog` using [`NarrativeBoolFormat::Literal`].
#[must_use]
pub fn validate_dialogue_localization(
    graph: &DialogueGraphAsset,
    catalog: &LocalizationCatalog,
) -> NarrativeLocReport {
    let mut report = NarrativeLocReport::default();
    let bools = ResolvedBoolLabels::literal();
    validate_dialogue_against(
        graph,
        ValidationTarget::Catalog(catalog),
        &bools,
        &mut report,
    );
    report
}

/// Validates every dialogue text key, argument signature, boolean label key, and plural contract
/// against a [`Localization`] instance (following its active locale fallback chain).
#[must_use]
pub fn validate_dialogue_localization_with_options(
    graph: &DialogueGraphAsset,
    localization: &Localization,
    bool_format: &NarrativeBoolFormat,
) -> NarrativeLocReport {
    let mut report = NarrativeLocReport::default();
    let bools =
        ResolvedBoolLabels::validate_from_localization(localization, bool_format, &mut report);
    validate_dialogue_against(
        graph,
        ValidationTarget::Localization(localization),
        &bools,
        &mut report,
    );
    report
}

fn validate_dialogue_against(
    graph: &DialogueGraphAsset,
    target: ValidationTarget<'_>,
    bools: &ResolvedBoolLabels,
    report: &mut NarrativeLocReport,
) {
    for node in graph.nodes() {
        match &node.kind {
            DialogueNodeKind::Line {
                speaker_key,
                text_key,
                args,
                plural_count,
                ..
            } => {
                if let Some(speaker) = speaker_key {
                    let owner = format!("dialogue:{}/node:{}/speaker", graph.graph_id(), node.id);
                    target.validate_entry(&owner, speaker, &[], None, bools, report);
                }
                let owner = format!("dialogue:{}/node:{}/text", graph.graph_id(), node.id);
                target.validate_entry(&owner, text_key, args, plural_count.as_ref(), bools, report);
            }
            DialogueNodeKind::Choice {
                prompt_key,
                prompt_args,
                prompt_plural_count,
                options,
            } => {
                if let Some(prompt) = prompt_key {
                    let owner = format!("dialogue:{}/node:{}/prompt", graph.graph_id(), node.id);
                    target.validate_entry(
                        &owner,
                        prompt,
                        prompt_args,
                        prompt_plural_count.as_ref(),
                        bools,
                        report,
                    );
                }
                for option in options {
                    let owner = format!(
                        "dialogue:{}/node:{}/choice:{}",
                        graph.graph_id(),
                        node.id,
                        option.choice_id
                    );
                    target.validate_entry(
                        &owner,
                        &option.text_key,
                        &option.args,
                        option.plural_count.as_ref(),
                        bools,
                        report,
                    );
                }
            }
            DialogueNodeKind::Branch { .. }
            | DialogueNodeKind::Mutate { .. }
            | DialogueNodeKind::Command { .. }
            | DialogueNodeKind::Jump { .. }
            | DialogueNodeKind::End => {}
        }
    }
}

/// Validates every quest title, description, stage title, and objective description key/placeholder/
/// plural contract in `catalog` directly against `loc_catalog`.
#[must_use]
pub fn validate_quest_localization(
    catalog: &QuestCatalogAsset,
    loc_catalog: &LocalizationCatalog,
) -> NarrativeLocReport {
    let mut report = NarrativeLocReport::default();
    let bools = ResolvedBoolLabels::literal();
    validate_quest_against(
        catalog,
        ValidationTarget::Catalog(loc_catalog),
        &bools,
        &mut report,
    );
    report
}

/// Validates every quest localization key and signature against a [`Localization`] fallback chain.
#[must_use]
pub fn validate_quest_localization_with_options(
    catalog: &QuestCatalogAsset,
    localization: &Localization,
    bool_format: &NarrativeBoolFormat,
) -> NarrativeLocReport {
    let mut report = NarrativeLocReport::default();
    let bools =
        ResolvedBoolLabels::validate_from_localization(localization, bool_format, &mut report);
    validate_quest_against(
        catalog,
        ValidationTarget::Localization(localization),
        &bools,
        &mut report,
    );
    report
}

fn validate_quest_against(
    catalog: &QuestCatalogAsset,
    target: ValidationTarget<'_>,
    bools: &ResolvedBoolLabels,
    report: &mut NarrativeLocReport,
) {
    for quest in catalog.quests() {
        let title_owner = format!("quest:{}/title", quest.quest_id);
        target.validate_entry(&title_owner, &quest.title_key, &[], None, bools, report);

        let desc_owner = format!("quest:{}/description", quest.quest_id);
        target.validate_entry(
            &desc_owner,
            &quest.description_key,
            &[],
            None,
            bools,
            report,
        );

        for stage in &quest.stages {
            let stage_owner = format!("quest:{}/stage:{}/title", quest.quest_id, stage.stage_id);
            target.validate_entry(&stage_owner, &stage.title_key, &[], None, bools, report);

            for obj in &stage.objectives {
                let obj_owner = format!(
                    "quest:{}/stage:{}/objective:{}",
                    quest.quest_id, stage.stage_id, obj.objective_id
                );
                target.validate_entry(
                    &obj_owner,
                    &obj.description_key,
                    &obj.args,
                    obj.plural_count.as_ref(),
                    bools,
                    report,
                );
            }
        }
    }
}

/// Strictly formats a runtime [`DialogueStepOutcome::Line`] or [`DialogueStepOutcome::Choices`]
/// using `localization` and `bool_format`. Returns `Ok(None)` for `Command`/`Finished` outcomes.
pub fn format_dialogue_outcome(
    localization: &Localization,
    outcome: &DialogueStepOutcome,
    bool_format: &NarrativeBoolFormat,
) -> Result<Option<FormattedDialogueOutput>, NarrativeLocError> {
    let bools = ResolvedBoolLabels::from_localization(localization, bool_format)?;
    let render_args = |key: &str,
                       args: &BTreeMap<String, NarrativeValue>,
                       plural: Option<i64>|
     -> Result<String, NarrativeLocError> {
        let mapped: Vec<(&str, LocArg<'_>)> = args
            .iter()
            .map(|(name, val)| (name.as_str(), bools.map_value(val)))
            .collect();
        let (_, text) = localization.validate_template_call(key, &mapped, plural)?;
        Ok(text)
    };
    match outcome {
        DialogueStepOutcome::Line {
            node_id,
            speaker_key,
            text_key,
            resolved_args,
            plural_count,
        } => {
            let speaker = match speaker_key {
                Some(key) => Some(localization.validate_template_call(key, &[], None)?.1),
                None => None,
            };
            let text = render_args(text_key, resolved_args, *plural_count)?;
            Ok(Some(FormattedDialogueOutput::Line {
                node_id: node_id.clone(),
                speaker,
                text,
            }))
        }
        DialogueStepOutcome::Choices {
            node_id,
            prompt_key,
            prompt_args,
            prompt_plural_count,
            options,
        } => {
            let prompt = match prompt_key {
                Some(key) => Some(render_args(key, prompt_args, *prompt_plural_count)?),
                None => None,
            };
            let mut formatted_options = Vec::with_capacity(options.len());
            for option in options {
                let text =
                    render_args(&option.text_key, &option.resolved_args, option.plural_count)?;
                formatted_options.push(FormattedChoiceOption {
                    choice_id: option.choice_id.clone(),
                    text,
                });
            }
            Ok(Some(FormattedDialogueOutput::Choices {
                node_id: node_id.clone(),
                prompt,
                options: formatted_options,
            }))
        }
        DialogueStepOutcome::Command { .. } | DialogueStepOutcome::Finished { .. } => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_content::loc::LocEntry;

    #[test]
    fn non_int_literal_plural_count_emits_diagnostic_instead_of_coercing() {
        let locale = LocaleId::parse("en").unwrap();
        let catalog = LocalizationCatalog::new(
            locale.clone(),
            vec![],
            BTreeMap::from([(
                "dlg.cells".to_owned(),
                LocEntry::Plural(BTreeMap::from([
                    (PluralCategory::One, "{count} cell".to_owned()),
                    (PluralCategory::Other, "{count} cells".to_owned()),
                ])),
            )]),
        )
        .unwrap();
        let bools = ResolvedBoolLabels::literal();
        let mut report = NarrativeLocReport::default();

        ValidationTarget::Catalog(&catalog).validate_entry(
            "dialogue:test/node:n1/text",
            "dlg.cells",
            &[],
            Some(&NarrativeArgSource::Literal(NarrativeValue::Bool(true))),
            &bools,
            &mut report,
        );
        ValidationTarget::Catalog(&catalog).validate_entry(
            "dialogue:test/node:n2/text",
            "dlg.cells",
            &[],
            Some(&NarrativeArgSource::Literal(NarrativeValue::Text(
                "many".into(),
            ))),
            &bools,
            &mut report,
        );

        assert_eq!(report.diagnostics.len(), 2);
        assert!(matches!(
            &report.diagnostics[0].kind,
            NarrativeLocIssueKind::FormatError {
                locale: loc,
                key,
                message,
            } if loc == &locale && key == "dlg.cells" && message.contains("Bool")
        ));
        assert!(matches!(
            &report.diagnostics[1].kind,
            NarrativeLocIssueKind::FormatError {
                locale: loc,
                key,
                message,
            } if loc == &locale && key == "dlg.cells" && message.contains("Text")
        ));
    }
}
