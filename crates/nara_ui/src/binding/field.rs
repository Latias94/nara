use std::{borrow::Cow, sync::Arc};

use fret_data::UiValueCodec;

use super::{UiBindable, UiValue};

/// Field operations shared by derived bindings and their nested leaves.
pub trait UiField {
    /// An empty child denotes a leaf only when there was no separator.
    fn split_path(path: &str) -> Option<(&str, &str)> {
        if path.split('.').any(|segment| {
            segment.is_empty()
                || segment
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
        }) {
            return None;
        }
        Some(path.split_once('.').unwrap_or((path, "")))
    }

    fn collect_paths(name: &'static str, paths: &mut Vec<Cow<'static, str>>) {
        paths.push(Cow::Borrowed(name));
    }

    fn read(&self, child: &str) -> Option<UiValue>;

    fn write(&mut self, child: &str, value: &UiValue) -> bool;
}

impl<T: UiBindable + ?Sized> UiField for T {
    fn collect_paths(name: &'static str, paths: &mut Vec<Cow<'static, str>>) {
        paths.extend(
            T::ui_fields()
                .into_iter()
                .map(|child| Cow::Owned(format!("{name}.{child}"))),
        );
    }

    fn read(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            return None;
        }
        self.ui_field(child)
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        !child.is_empty() && self.set_ui_field(child, value)
    }
}

fn accept<T: PartialEq>(current: &mut T, value: Option<T>) -> bool {
    let Some(value) = value else {
        return false;
    };
    if *current != value {
        *current = value;
    }
    true
}

macro_rules! leaf {
    ($($ty:ty),+ $(,)?) => {$(
        impl UiField for $ty {
            fn read(&self, child: &str) -> Option<UiValue> {
                if child.is_empty() { self.clone().encode() } else { None }
            }

            fn write(&mut self, child: &str, value: &UiValue) -> bool {
                child.is_empty() && accept(self, Self::decode(value))
            }
        }
    )+};
}

leaf!(
    bool,
    i32,
    i64,
    u32,
    u64,
    usize,
    f32,
    f64,
    Arc<str>,
    [f32; 2],
    [f32; 3],
    [f32; 4]
);

macro_rules! small_integer {
    ($($ty:ty),+ $(,)?) => {$(
        impl UiField for $ty {
            fn read(&self, child: &str) -> Option<UiValue> {
                child.is_empty().then(|| UiValue::I64(*self as i64))
            }

            fn write(&mut self, child: &str, value: &UiValue) -> bool {
                child.is_empty() && accept(self, i64::decode(value).and_then(|value| value.try_into().ok()))
            }
        }
    )+};
}

small_integer!(i8, i16, isize, u8, u16);

impl UiField for String {
    fn read(&self, child: &str) -> Option<UiValue> {
        child.is_empty().then(|| UiValue::Str(self.as_str().into()))
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        let Some(value) = String::borrow(value).filter(|_| child.is_empty()) else {
            return false;
        };
        if self != value {
            self.replace_range(.., value);
        }
        true
    }
}

impl UiField for UiValue {
    fn read(&self, child: &str) -> Option<UiValue> {
        child.is_empty().then(|| self.clone())
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        if !child.is_empty() {
            return false;
        }
        if self != value {
            self.clone_from(value);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{UiBindable, UiValue};
    use core::primitive::{i32 as str, u8 as bool};
    const SENTINEL: u8 = 255;
    use SENTINEL as field;
    use SENTINEL as fields;
    use SENTINEL as value;
    use SENTINEL as name;
    use SENTINEL as child;

    #[derive(UiBindable)]
    struct Hud {
        score: str,
        rank: bool,
    }

    #[derive(UiBindable)]
    struct Model {
        hud: Hud,
    }

    #[test]
    fn malformed_paths_cannot_read_or_mutate_leaves() {
        let mut model = Model {
            hud: Hud { score: 7, rank: 1 },
        };
        for path in [
            "",
            ".",
            "hud.",
            ".hud.score",
            "hud.score.",
            "hud..score",
            "hud.score..",
            "hud.rank.",
        ] {
            assert_eq!(model.ui_field(path), None, "{path:?}");
            assert!(!model.set_ui_field(path, &UiValue::I64(99)), "{path:?}");
            assert_eq!((model.hud.score, model.hud.rank), (7, 1));
        }
        assert_eq!(model.hud.ui_field("score."), None);
        assert!(!model.hud.set_ui_field("score.", &UiValue::I64(99)));
        assert_eq!(model.hud.score, 7);
    }

    #[test]
    fn derive_handles_shadowed_primitives_and_constants() {
        assert_eq!([field, fields, value, name, child], [255; 5]);
        let mut model = Model {
            hud: Hud { score: 0, rank: 0 },
        };
        assert_eq!(Model::ui_fields(), ["hud.score", "hud.rank"]);
        assert!(model.set_ui_field("hud.score", &UiValue::I64(12)));
        assert_eq!(model.ui_field("hud.score"), Some(UiValue::I64(12)));
    }
}

#[cfg(test)]
mod nested_tests {
    use super::{UiBindable, UiValue};

    #[derive(UiBindable)]
    struct Score<T: ?Sized> {
        score: i32,
        #[ui(skip)]
        tail: T,
    }

    #[test]
    fn skipped_slice_tail_does_not_require_a_sized_model() {
        let mut model = Score {
            score: 7,
            tail: [1u8, 2],
        };
        let model: &mut Score<[u8]> = &mut model;
        assert_eq!(Score::<[u8]>::ui_fields(), ["score"]);
        assert_eq!(model.ui_field("score"), Some(UiValue::I64(7)));
        assert!(model.set_ui_field("score", &UiValue::I64(9)));
        assert_eq!(model.score, 9);
        assert_eq!(&model.tail, &[1, 2]);
    }

    struct ScalarSlider(i64);

    impl UiBindable for ScalarSlider {
        const FIELDS: &'static [&'static str] = &["gain"];

        fn ui_field(&self, _: &str) -> Option<UiValue> {
            Some(UiValue::I64(self.0))
        }

        fn set_ui_field(&mut self, _: &str, value: &UiValue) -> bool {
            let UiValue::I64(gain) = value else {
                return false;
            };
            self.0 = *gain;
            true
        }
    }

    #[derive(UiBindable)]
    struct Mixer {
        slider: ScalarSlider,
    }

    #[test]
    fn invalid_paths_never_reach_permissive_nested_bindings() {
        let mut mixer = Mixer {
            slider: ScalarSlider(7),
        };
        for path in [
            "slider",
            "slider.",
            "slider. gain",
            "slider.gain\t",
            "slider.ga\u{2003}in",
            "slider.gain. x",
            "slider..gain",
        ] {
            assert_eq!(mixer.ui_field(path), None, "{path:?}");
            assert!(!mixer.set_ui_field(path, &UiValue::I64(9)), "{path:?}");
            assert_eq!(mixer.slider.0, 7);
        }
        assert!(mixer.set_ui_field("slider.gain", &UiValue::I64(9)));
        assert_eq!(mixer.ui_field("slider.gain"), Some(UiValue::I64(9)));
    }
}
