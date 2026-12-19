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

    pub fn guard_slider(
        &mut self,
        kind: nara_reflect::ComponentValueKind,
        values: &[Option<nara_reflect::ComponentValue>],
    ) -> bool {
        let Some((min, max, ..)) = self.slider else {
            return false;
        };
        use nara_reflect::ComponentValueKind::*;
        let valid = match kind {
            I64 => min >= f64::from(i32::MIN) && max <= f64::from(i32::MAX),
            U64 => min >= 0. && max <= f64::from(u32::MAX),
            F64 => min.is_finite() && max.is_finite(),
            _ => false,
        } && values
            .iter()
            .all(|v| v.as_ref().and_then(super::numeric::displayed).is_some());
        if !valid {
            self.kind = None;
            self.slider = None;
        }
        !valid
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
#[test]
fn integer_sliders_fall_back_for_any_large_target_or_range_without_losing_badges() {
    use nara_reflect::{ComponentValue as V, ComponentValueKind as K};
    for (kind, value, min, max) in [
        (K::U64, V::U64(u64::MAX), 0., 100.),
        (K::I64, V::I64(i64::MIN), -1., 1.),
        (K::U64, V::U64(4), 0., u64::MAX as f64),
    ] {
        let mut presentation = Presentation {
            kind: Some("slider"),
            slider: Some((min, max, 1., None)),
            decorations: vec![UiValue::Bool(true)],
        };
        assert!(presentation.guard_slider(kind, &[Some(V::U64(1)), Some(value)]));
        assert!(presentation.kind.is_none());
        assert_eq!(presentation.decorations.len(), 1);
    }
}
