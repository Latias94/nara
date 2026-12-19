use super::{UiValue, list, obj};
use nara_editor_core::{InspectorControlSpec, InspectorResolution};

#[derive(Default)]
pub(super) struct Presentation {
    pub kind: Option<&'static str>,
    slider: Option<(f64, f64, f64, Option<String>)>,
    decorations: Vec<UiValue>,
}

impl Presentation {
    pub fn new(resolution: InspectorResolution) -> Self {
        let mut view = Self::default();
        if let Some((id, spec)) = resolution.replacement {
            match spec {
                InspectorControlSpec::Slider {
                    min,
                    max,
                    step,
                    unit,
                } => {
                    view.kind = Some("slider");
                    view.slider = Some((min, max, step, unit));
                }
                _ => {
                    view.kind = Some("display");
                    view.decorate(id.as_str(), spec);
                }
            }
        }
        for conflict in resolution.conflicts {
            let names = conflict
                .candidates
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            view.decorate(
                "conflict",
                InspectorControlSpec::ReadOnlyColumn {
                    label: "Conflicting replacements".into(),
                    text: names,
                },
            );
        }
        for (id, spec) in resolution.decorations {
            view.decorate(id.as_str(), spec);
        }
        view
    }

    fn decorate(&mut self, id: &str, spec: InspectorControlSpec) {
        let (kind, label, text, ratio) = match spec {
            InspectorControlSpec::ReadOnlyBadge { label, text } => ("badge", label, text, 0.),
            InspectorControlSpec::ReadOnlyColumn { label, text } => ("column", label, text, 0.),
            InspectorControlSpec::PercentageBar { label, ratio } => {
                ("bar", label, format!("{:.2}%", ratio * 100.), ratio)
            }
            InspectorControlSpec::Slider { .. } => return,
        };
        self.decorations.push(obj([
            ("id", id.into()),
            ("kind", kind.into()),
            ("label", label.into()),
            ("text", text.into()),
            ("ratio", UiValue::F64(ratio)),
        ]));
    }

    pub fn ports(self) -> [(&'static str, UiValue); 5] {
        let (min, max, step, unit) = self.slider.unwrap_or_default();
        [
            ("slider_min", UiValue::F64(min)),
            ("slider_max", UiValue::F64(max)),
            ("slider_step", UiValue::F64(step)),
            ("slider_unit", unit.unwrap_or_default().into()),
            ("decorations", list(self.decorations)),
        ]
    }
}
