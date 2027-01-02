use std::{borrow::Cow, sync::Arc};

use fret_data::UiValueCodec;

use super::{UiBindable, UiFromValue, UiValue};

/// Builds a [`UiValue::Object`] from static field names and encoded values.
#[doc(hidden)]
pub fn build_ui_object<const N: usize>(entries: [(&'static str, UiValue); N]) -> UiValue {
    if N == 0 {
        return UiValue::empty_object();
    }
    UiValue::Object(Arc::new(
        entries
            .into_iter()
            .map(|(name, value)| (name.into(), value))
            .collect(),
    ))
}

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

    /// Projects this field as a single whole record value (used by `#[ui(record)]`).
    fn read_record(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            self.to_ui_value()
        } else {
            None
        }
    }

    /// Writes this field as a single whole record value (used by `#[ui(record)]`).
    fn write_record(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    /// Encodes this field as a whole [`UiValue`] for list, option, and record projection.
    fn to_ui_value(&self) -> Option<UiValue> {
        None
    }

    /// Reports whether `value` can be applied atomically to `self` without mutating state.
    fn can_apply_ui_value(&self, _value: &UiValue) -> bool {
        false
    }

    /// Applies a whole [`UiValue`] atomically in place without partial mutation on rejection.
    fn apply_ui_value(&mut self, _value: &UiValue) -> bool {
        false
    }

    /// Whether omitting this field from a [`UiValue::Object`] is valid (true for `Option<T>`).
    fn accepts_missing_ui_value() -> bool {
        false
    }

    /// Applies an omitted object field (resets `Option<T>` to `None`).
    fn apply_missing_ui_value(&mut self) -> bool {
        false
    }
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

    fn to_ui_value(&self) -> Option<UiValue> {
        UiBindable::to_ui_value(self)
    }

    fn can_apply_ui_value(&self, value: &UiValue) -> bool {
        UiBindable::can_apply_ui_value(self, value)
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        UiBindable::apply_ui_value(self, value)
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
                if child.is_empty() { self.to_ui_value() } else { None }
            }

            fn write(&mut self, child: &str, value: &UiValue) -> bool {
                child.is_empty() && self.apply_ui_value(value)
            }

            fn to_ui_value(&self) -> Option<UiValue> {
                self.clone().encode()
            }

            fn can_apply_ui_value(&self, value: &UiValue) -> bool {
                Self::decode(value).is_some()
            }

            fn apply_ui_value(&mut self, value: &UiValue) -> bool {
                accept(self, Self::decode(value))
            }
        }

        impl UiFromValue for $ty {
            fn from_ui_value(value: &UiValue) -> Option<Self> {
                Self::decode(value)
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
                if child.is_empty() { self.to_ui_value() } else { None }
            }

            fn write(&mut self, child: &str, value: &UiValue) -> bool {
                child.is_empty() && self.apply_ui_value(value)
            }

            fn to_ui_value(&self) -> Option<UiValue> {
                Some(UiValue::I64(*self as i64))
            }

            fn can_apply_ui_value(&self, value: &UiValue) -> bool {
                <Self as UiFromValue>::from_ui_value(value).is_some()
            }

            fn apply_ui_value(&mut self, value: &UiValue) -> bool {
                accept(self, <Self as UiFromValue>::from_ui_value(value))
            }
        }

        impl UiFromValue for $ty {
            fn from_ui_value(value: &UiValue) -> Option<Self> {
                i64::decode(value).and_then(|value| value.try_into().ok())
            }
        }
    )+};
}

small_integer!(i8, i16, isize, u8, u16);

impl UiField for String {
    fn read(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            self.to_ui_value()
        } else {
            None
        }
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    fn to_ui_value(&self) -> Option<UiValue> {
        Some(UiValue::from(self.as_str()))
    }

    fn can_apply_ui_value(&self, value: &UiValue) -> bool {
        String::borrow(value).is_some()
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        let Some(value) = String::borrow(value) else {
            return false;
        };
        if self != value {
            self.replace_range(.., value);
        }
        true
    }
}

impl UiFromValue for String {
    fn from_ui_value(value: &UiValue) -> Option<Self> {
        String::decode(value)
    }
}

impl UiField for UiValue {
    fn read(&self, child: &str) -> Option<UiValue> {
        child.is_empty().then(|| self.clone())
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    fn to_ui_value(&self) -> Option<UiValue> {
        Some(self.clone())
    }

    fn can_apply_ui_value(&self, _value: &UiValue) -> bool {
        true
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        if self != value {
            self.clone_from(value);
        }
        true
    }
}

impl UiFromValue for UiValue {
    fn from_ui_value(value: &UiValue) -> Option<Self> {
        Some(value.clone())
    }
}

impl<T: UiField + UiFromValue> UiField for Option<T> {
    fn read(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            self.to_ui_value()
        } else {
            None
        }
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    fn to_ui_value(&self) -> Option<UiValue> {
        match self {
            Some(value) => value.to_ui_value(),
            None => Some(UiValue::Null),
        }
    }

    fn can_apply_ui_value(&self, value: &UiValue) -> bool {
        if matches!(value, UiValue::Null) {
            return true;
        }
        match self {
            Some(current) => current.can_apply_ui_value(value) || T::from_ui_value(value).is_some(),
            None => T::from_ui_value(value).is_some(),
        }
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        if matches!(value, UiValue::Null) {
            if let Some(current) = self
                && current.to_ui_value() == Some(UiValue::Null)
            {
                return true;
            }
            *self = None;
            return true;
        }
        match self {
            Some(current) => {
                if current.can_apply_ui_value(value) {
                    current.apply_ui_value(value)
                } else if let Some(created) = T::from_ui_value(value) {
                    *current = created;
                    true
                } else {
                    false
                }
            }
            None => {
                let Some(created) = T::from_ui_value(value) else {
                    return false;
                };
                *self = Some(created);
                true
            }
        }
    }

    fn accepts_missing_ui_value() -> bool {
        true
    }

    fn apply_missing_ui_value(&mut self) -> bool {
        if let Some(current) = self
            && current.to_ui_value() == Some(UiValue::Null)
        {
            return true;
        }
        *self = None;
        true
    }
}

impl<T: UiFromValue> UiFromValue for Option<T> {
    fn from_ui_value(value: &UiValue) -> Option<Self> {
        if matches!(value, UiValue::Null) {
            Some(None)
        } else {
            T::from_ui_value(value).map(Some)
        }
    }

    fn from_missing_ui_value() -> Option<Self> {
        Some(None)
    }
}

fn slice_to_ui_value<T: UiField>(slice: &[T]) -> Option<UiValue> {
    if slice.is_empty() {
        return Some(UiValue::empty_list());
    }
    let mut encoded = Vec::with_capacity(slice.len());
    for item in slice {
        encoded.push(item.to_ui_value()?);
    }
    Some(UiValue::from(encoded))
}

fn slice_can_apply_in_place<T: UiField>(slice: &[T], items: &[UiValue]) -> bool {
    slice.len() == items.len()
        && slice
            .iter()
            .zip(items)
            .all(|(slot, item)| slot.can_apply_ui_value(item))
}

fn slice_apply_in_place<T: UiField>(slice: &mut [T], items: &[UiValue]) -> bool {
    if !slice_can_apply_in_place(slice, items) {
        return false;
    }
    if slice.len() <= 1 {
        return slice
            .iter_mut()
            .zip(items)
            .all(|(slot, item)| slot.apply_ui_value(item));
    }
    let mut applied: Vec<(usize, Option<UiValue>)> = Vec::with_capacity(slice.len());
    for (index, item) in items.iter().enumerate() {
        let previous = slice[index].to_ui_value();
        if !slice[index].apply_ui_value(item) {
            if let Some(previous) = previous {
                let _ = slice[index].apply_ui_value(&previous);
            }
            for (prev_index, prev_value) in applied.into_iter().rev() {
                if let Some(prev_value) = prev_value {
                    let _ = slice[prev_index].apply_ui_value(&prev_value);
                }
            }
            return false;
        }
        applied.push((index, previous));
    }
    true
}

fn decode_vec_from_list<T: UiFromValue>(items: &[UiValue]) -> Option<Vec<T>> {
    let mut decoded = Vec::with_capacity(items.len());
    for item in items {
        decoded.push(T::from_ui_value(item)?);
    }
    Some(decoded)
}

impl<T: UiField> UiField for Vec<T> {
    fn read(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            self.to_ui_value()
        } else {
            None
        }
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    fn to_ui_value(&self) -> Option<UiValue> {
        slice_to_ui_value(self)
    }

    fn can_apply_ui_value(&self, value: &UiValue) -> bool {
        value
            .as_list()
            .is_some_and(|items| slice_can_apply_in_place(self, items))
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        value
            .as_list()
            .is_some_and(|items| slice_apply_in_place(self, items))
    }
}

impl<T: UiFromValue> UiFromValue for Vec<T> {
    fn from_ui_value(value: &UiValue) -> Option<Self> {
        decode_vec_from_list(value.as_list()?)
    }
}

impl<T: UiField> UiField for Box<[T]> {
    fn read(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            self.to_ui_value()
        } else {
            None
        }
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    fn to_ui_value(&self) -> Option<UiValue> {
        slice_to_ui_value(self)
    }

    fn can_apply_ui_value(&self, value: &UiValue) -> bool {
        value
            .as_list()
            .is_some_and(|items| slice_can_apply_in_place(self, items))
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        value
            .as_list()
            .is_some_and(|items| slice_apply_in_place(self, items))
    }
}

impl<T: UiFromValue> UiFromValue for Box<[T]> {
    fn from_ui_value(value: &UiValue) -> Option<Self> {
        decode_vec_from_list(value.as_list()?).map(Vec::into_boxed_slice)
    }
}

/// Element types permitted inside fixed-size array bindings `[T; N]`.
///
/// Excludes bare `f32` so `[f32; 2]`, `[f32; 3]`, and `[f32; 4]` remain vector leaves,
/// while supporting nested fixed arrays such as `[[f32; 3]; 8]` and `[[i32; 2]; 2]` recursively.
#[doc(hidden)]
pub trait UiArrayElement: UiField + Sized {}

impl<T: UiBindable> UiArrayElement for T {}
impl<T: UiField + UiFromValue> UiArrayElement for Option<T> {}
impl<T: UiField> UiArrayElement for Vec<T> {}
impl<T: UiField> UiArrayElement for Box<[T]> {}
impl<T: UiArrayElement, const M: usize> UiArrayElement for [T; M] {}

macro_rules! array_element_leaf {
    ($($ty:ty),+ $(,)?) => {$(
        impl UiArrayElement for $ty {}
    )+};
}

array_element_leaf!(
    bool,
    i8,
    i16,
    i32,
    i64,
    isize,
    u8,
    u16,
    u32,
    u64,
    usize,
    f64,
    String,
    Arc<str>,
    UiValue,
    [f32; 2],
    [f32; 3],
    [f32; 4],
);

impl<T: UiArrayElement, const N: usize> UiField for [T; N] {
    fn read(&self, child: &str) -> Option<UiValue> {
        if child.is_empty() {
            self.to_ui_value()
        } else {
            None
        }
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        child.is_empty() && self.apply_ui_value(value)
    }

    fn to_ui_value(&self) -> Option<UiValue> {
        slice_to_ui_value(self)
    }

    fn can_apply_ui_value(&self, value: &UiValue) -> bool {
        value
            .as_list()
            .is_some_and(|items| slice_can_apply_in_place(self, items))
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        value
            .as_list()
            .is_some_and(|items| slice_apply_in_place(self, items))
    }
}

impl<T: UiArrayElement + UiFromValue, const N: usize> UiFromValue for [T; N] {
    fn from_ui_value(value: &UiValue) -> Option<Self> {
        let items = value.as_list()?;
        if items.len() != N {
            return None;
        }
        decode_vec_from_list(items)?.try_into().ok()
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
    use SENTINEL as map;
    use SENTINEL as key;
    use SENTINEL as entry;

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
        assert_eq!(
            [field, fields, value, name, child, map, key, entry],
            [255; 8]
        );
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
    fn skipped_slice_tail_and_type_alias_dst_do_not_require_a_sized_model() {
        type ScoreTail = Score<[u8]>;

        #[derive(UiBindable)]
        struct Outer {
            tail: ScoreTail,
        }

        #[derive(UiBindable)]
        struct OuterWithHeader {
            header: i32,
            tail: ScoreTail,
        }

        #[derive(UiBindable)]
        struct GenericOuter<T: ?Sized> {
            header: i32,
            tail: Score<T>,
        }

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

        // Verify non-generic type-alias DST structs compile for all `UiBindable` methods.
        assert_eq!(Outer::ui_fields(), ["tail.score"]);
        assert_eq!(OuterWithHeader::ui_fields(), ["header", "tail.score"]);
        let exercise_outer: fn(&mut Outer) -> bool = |outer| {
            outer.ui_field("tail.score").is_some()
                && outer.set_ui_field("tail.score", &UiValue::I64(19))
                && outer
                    .to_ui_value()
                    .is_some_and(|val| outer.can_apply_ui_value(&val) && outer.apply_ui_value(&val))
        };
        let exercise_with_header: fn(&mut OuterWithHeader) -> bool = |with_header| {
            with_header.ui_field("header").is_some()
                && with_header.set_ui_field("tail.score", &UiValue::I64(77))
                && with_header.to_ui_value().is_some_and(|val| {
                    with_header.can_apply_ui_value(&val) && with_header.apply_ui_value(&val)
                })
        };
        let _ = std::hint::black_box((exercise_outer, exercise_with_header));

        let mut with_header = GenericOuter {
            header: 1,
            tail: Score {
                score: 2,
                tail: [9u8, 10],
            },
        };
        let with_header: &mut GenericOuter<[u8]> = &mut with_header;
        assert_eq!(GenericOuter::<[u8]>::ui_fields(), ["header", "tail.score"]);
        let updated = super::build_ui_object([
            ("header", UiValue::I64(42)),
            (
                "tail",
                super::build_ui_object([("score", UiValue::I64(77))]),
            ),
        ]);
        assert!(with_header.apply_ui_value(&updated));
        assert_eq!(with_header.header, 42);
        assert_eq!(with_header.tail.score, 77);
        assert_eq!(&with_header.tail.tail, &[9, 10]);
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

#[cfg(test)]
mod collection_and_record_tests {
    use super::{UiBindable, UiFromValue, UiValue, build_ui_object};

    // Intentionally omits `Default` and `Clone` to prove zero reliance on either.
    #[derive(Debug, PartialEq, Eq, UiBindable, UiFromValue)]
    struct Skill {
        id: String,
        cost: u8,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct Stats {
        hp: i32,
        mp: i32,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct PartyMember {
        id: String,
        stats: Stats,
        skills: Vec<Skill>,
        nickname: Option<String>,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct RowWithSkip {
        id: String,
        cost: u8,
        #[ui(skip)]
        secret_tag: u64,
    }

    #[derive(Debug, PartialEq, Eq, UiBindable)]
    struct BattleModel {
        party: Vec<PartyMember>,
        fixed_skills: [Skill; 2],
        boxed_tags: Box<[String]>,
        active_target: Option<Skill>,
        banner: Option<String>,
        #[ui(record)]
        active_hero: Stats,
        #[ui(record, rename = "boss")]
        enemy_stats: Stats,
        dotted_hero: Stats,
        cached_rows: Vec<RowWithSkip>,
    }

    #[test]
    fn ui_fields_distinguishes_record_containers_and_default_dotted_structs() {
        assert_eq!(
            BattleModel::ui_fields(),
            [
                "party",
                "fixed_skills",
                "boxed_tags",
                "active_target",
                "banner",
                "active_hero",
                "boss",
                "dotted_hero.hp",
                "dotted_hero.mp",
                "cached_rows",
            ]
        );
    }

    #[test]
    fn record_and_dotted_struct_contracts_coexist_cleanly() {
        let mut model = BattleModel {
            party: vec![],
            fixed_skills: [
                Skill {
                    id: "slash".into(),
                    cost: 2,
                },
                Skill {
                    id: "guard".into(),
                    cost: 0,
                },
            ],
            boxed_tags: vec!["front".into(), "buffed".into()].into_boxed_slice(),
            active_target: None,
            banner: Some("Turn 1".into()),
            active_hero: Stats { hp: 80, mp: 20 },
            enemy_stats: Stats { hp: 200, mp: 50 },
            dotted_hero: Stats { hp: 40, mp: 10 },
            cached_rows: vec![RowWithSkip {
                id: "r1".into(),
                cost: 3,
                secret_tag: 0xDEAD,
            }],
        };

        // `#[ui(record)]` exposes whole object and rejects dotted subpaths.
        let expected_hero = build_ui_object([("hp", UiValue::I64(80)), ("mp", UiValue::I64(20))]);
        assert_eq!(model.ui_field("active_hero"), Some(expected_hero));
        assert_eq!(model.ui_field("active_hero.hp"), None);
        assert!(!model.set_ui_field("active_hero.hp", &UiValue::I64(1)));
        assert_eq!(model.active_hero.hp, 80);

        // `#[ui(record, rename = "boss")]` uses renamed path.
        assert_eq!(model.ui_field("enemy_stats"), None);
        assert!(model.set_ui_field(
            "boss",
            &build_ui_object([("hp", UiValue::I64(150)), ("mp", UiValue::I64(30))]),
        ));
        assert_eq!(model.enemy_stats, Stats { hp: 150, mp: 30 });

        // Default nested struct still exposes dotted paths and rejects bare path.
        assert_eq!(model.ui_field("dotted_hero"), None);
        assert!(!model.set_ui_field(
            "dotted_hero",
            &build_ui_object([("hp", UiValue::I64(1)), ("mp", UiValue::I64(1))]),
        ));
        assert_eq!(model.ui_field("dotted_hero.hp"), Some(UiValue::I64(40)));
        assert!(model.set_ui_field("dotted_hero.hp", &UiValue::I64(45)));
        assert_eq!(model.dotted_hero.hp, 45);

        // Fixed array and boxed slice round-trip in place; mismatched lengths are rejected.
        assert!(model.set_ui_field(
            "fixed_skills",
            &UiValue::from(vec![
                build_ui_object([("id", UiValue::from("slash")), ("cost", UiValue::I64(4))]),
                build_ui_object([("id", UiValue::from("parry")), ("cost", UiValue::I64(1))]),
            ]),
        ));
        assert_eq!(model.fixed_skills[0].cost, 4);
        assert_eq!(model.fixed_skills[1].id, "parry");
        assert!(!model.set_ui_field(
            "fixed_skills",
            &UiValue::from(vec![build_ui_object([
                ("id", UiValue::from("only_one")),
                ("cost", UiValue::I64(1)),
            ])]),
        ));
        assert_eq!(model.fixed_skills[0].id, "slash");

        assert!(model.set_ui_field(
            "boxed_tags",
            &UiValue::from(vec![UiValue::from("back"), UiValue::from("shielded")]),
        ));
        assert_eq!(model.boxed_tags.as_ref(), ["back", "shielded"]);
        assert!(!model.set_ui_field("boxed_tags", &UiValue::from(vec![UiValue::from("solo")])));
        assert_eq!(model.boxed_tags.as_ref(), ["back", "shielded"]);
        assert_eq!(
            Box::<[String]>::from_ui_value(&UiValue::from(vec![UiValue::from("solo")])),
            Some(vec!["solo".into()].into_boxed_slice())
        );

        // `Option<Skill>` supports full None <-> Some round-trip via `UiFromValue`.
        assert!(model.set_ui_field(
            "active_target",
            &build_ui_object([("id", UiValue::from("focus")), ("cost", UiValue::I64(2))]),
        ));
        assert_eq!(
            model.active_target,
            Some(Skill {
                id: "focus".into(),
                cost: 2,
            })
        );
        assert!(model.set_ui_field("active_target", &UiValue::Null));
        assert_eq!(model.active_target, None);

        // Structs with `#[ui(skip)]` support in-place updates while preserving skipped fields,
        // and reject any length change (including clearing to `[]`).
        assert!(model.set_ui_field(
            "cached_rows",
            &UiValue::from(vec![build_ui_object([
                ("id", UiValue::from("r1")),
                ("cost", UiValue::I64(9)),
            ])]),
        ));
        assert_eq!(model.cached_rows[0].cost, 9);
        assert_eq!(model.cached_rows[0].secret_tag, 0xDEAD);
        assert!(!model.set_ui_field("cached_rows", &UiValue::empty_list()));
        assert_eq!(model.cached_rows.len(), 1);
        assert_eq!(model.cached_rows[0].secret_tag, 0xDEAD);
        assert!(!model.set_ui_field(
            "cached_rows",
            &UiValue::from(vec![
                build_ui_object([("id", UiValue::from("r1")), ("cost", UiValue::I64(1))]),
                build_ui_object([("id", UiValue::from("r2")), ("cost", UiValue::I64(2))]),
            ]),
        ));
        assert_eq!(model.cached_rows.len(), 1);
        assert_eq!(model.cached_rows[0].cost, 9);
    }

    #[test]
    fn malformed_objects_and_lists_are_rejected_atomically_without_partial_mutation() {
        let mut party = vec![
            PartyMember {
                id: "aria".into(),
                stats: Stats { hp: 100, mp: 30 },
                skills: vec![Skill {
                    id: "fire".into(),
                    cost: 5,
                }],
                nickname: Some("Pyro".into()),
            },
            PartyMember {
                id: "bran".into(),
                stats: Stats { hp: 120, mp: 10 },
                skills: vec![Skill {
                    id: "bash".into(),
                    cost: 3,
                }],
                nickname: None,
            },
        ];

        // Element 0 is valid, element 1 has out-of-range u8 cost (300): neither may mutate.
        let invalid_list = UiValue::from(vec![
            build_ui_object([
                ("id", UiValue::from("aria_mutated")),
                (
                    "stats",
                    build_ui_object([("hp", UiValue::I64(1)), ("mp", UiValue::I64(1))]),
                ),
                (
                    "skills",
                    UiValue::from(vec![build_ui_object([
                        ("id", UiValue::from("ice")),
                        ("cost", UiValue::I64(7)),
                    ])]),
                ),
                ("nickname", UiValue::Null),
            ]),
            build_ui_object([
                ("id", UiValue::from("bran_mutated")),
                (
                    "stats",
                    build_ui_object([("hp", UiValue::I64(2)), ("mp", UiValue::I64(2))]),
                ),
                (
                    "skills",
                    UiValue::from(vec![build_ui_object([
                        ("id", UiValue::from("bash")),
                        ("cost", UiValue::I64(300)),
                    ])]),
                ),
                ("nickname", UiValue::Null),
            ]),
        ]);
        assert!(!super::UiField::apply_ui_value(&mut party, &invalid_list));
        assert_eq!(party[0].id, "aria");
        assert_eq!(party[0].stats, Stats { hp: 100, mp: 30 });
        assert_eq!(party[0].skills[0].id, "fire");
        assert_eq!(party[0].nickname.as_deref(), Some("Pyro"));
        assert_eq!(party[1].id, "bran");

        // Unknown key inside a single record must reject without mutating earlier fields.
        let unknown_key = build_ui_object([
            ("id", UiValue::from("changed")),
            (
                "stats",
                build_ui_object([("hp", UiValue::I64(1)), ("mp", UiValue::I64(1))]),
            ),
            ("skills", UiValue::empty_list()),
            ("typo", UiValue::Bool(true)),
        ]);
        assert!(!party[0].apply_ui_value(&unknown_key));
        assert_eq!(party[0].id, "aria");

        // Missing required field must reject without mutating present fields.
        let missing_required = build_ui_object([("id", UiValue::from("changed"))]);
        assert!(!party[0].apply_ui_value(&missing_required));
        assert_eq!(party[0].id, "aria");

        // Missing optional field (`nickname`) resets `Option` to `None` cleanly.
        let omitted_optional = build_ui_object([
            ("id", UiValue::from("aria")),
            (
                "stats",
                build_ui_object([("hp", UiValue::I64(95)), ("mp", UiValue::I64(25))]),
            ),
            (
                "skills",
                UiValue::from(vec![build_ui_object([
                    ("id", UiValue::from("fire")),
                    ("cost", UiValue::I64(6)),
                ])]),
            ),
        ]);
        assert!(party[0].apply_ui_value(&omitted_optional));
        assert_eq!(party[0].stats, Stats { hp: 95, mp: 25 });
        assert_eq!(party[0].skills[0].cost, 6);
        assert_eq!(party[0].nickname, None);
    }

    #[test]
    fn empty_structs_and_nested_option_vec_containers_round_trip() {
        #[derive(Debug, PartialEq, Eq, UiBindable, UiFromValue)]
        struct Empty {}

        #[derive(Debug, PartialEq, Eq, UiBindable)]
        struct OnlySkipped {
            #[ui(skip)]
            token: u32,
        }

        #[derive(Debug, PartialEq, Eq, UiBindable)]
        struct NestedContainers {
            slots: Vec<Option<i32>>,
            tags: Option<Vec<String>>,
        }

        let mut empty = Empty {};
        assert_eq!(empty.to_ui_value(), Some(UiValue::empty_object()));
        assert!(empty.apply_ui_value(&UiValue::empty_object()));
        assert!(!empty.apply_ui_value(&build_ui_object([("extra", UiValue::I64(1))])));
        assert_eq!(
            Empty::from_ui_value(&UiValue::empty_object()),
            Some(Empty {})
        );

        let mut skipped = OnlySkipped { token: 77 };
        assert_eq!(skipped.to_ui_value(), Some(UiValue::empty_object()));
        assert!(skipped.apply_ui_value(&UiValue::empty_object()));
        assert_eq!(skipped.token, 77);

        let mut nested = NestedContainers {
            slots: vec![Some(1), None, Some(3)],
            tags: None,
        };
        assert_eq!(
            nested.ui_field("slots"),
            Some(UiValue::from(vec![
                UiValue::I64(1),
                UiValue::Null,
                UiValue::I64(3),
            ]))
        );
        assert_eq!(nested.ui_field("tags"), Some(UiValue::Null));
        assert!(nested.set_ui_field(
            "tags",
            &UiValue::from(vec![UiValue::from("rpg"), UiValue::from("hud")]),
        ));
        assert_eq!(nested.tags, Some(vec!["rpg".into(), "hud".into()]));
        assert!(nested.set_ui_field("tags", &UiValue::from(vec![UiValue::from("solo")])));
        assert_eq!(nested.tags, Some(vec!["solo".into()]));
        assert!(nested.set_ui_field(
            "slots",
            &UiValue::from(vec![UiValue::Null, UiValue::I64(9), UiValue::I64(3)]),
        ));
        assert_eq!(nested.slots, vec![None, Some(9), Some(3)]);
        assert!(!nested.set_ui_field(
            "slots",
            &UiValue::from(vec![UiValue::Null, UiValue::I64(9)])
        ));
        assert_eq!(nested.slots, vec![None, Some(9), Some(3)]);
    }

    #[test]
    fn recursive_structs_compile_and_round_trip_without_cyclic_bounds() {
        #[derive(Debug, PartialEq, Eq, UiBindable)]
        struct TreeNode {
            label: String,
            children: Vec<TreeNode>,
        }

        #[derive(Debug, PartialEq, Eq, UiBindable, UiFromValue)]
        struct ConstructibleTree {
            label: String,
            children: Vec<ConstructibleTree>,
        }

        #[derive(Debug, PartialEq, Eq, UiBindable)]
        struct GenericTree<T> {
            value: T,
            children: Vec<GenericTree<T>>,
        }

        let mut tree = TreeNode {
            label: "root".into(),
            children: vec![TreeNode {
                label: "leaf".into(),
                children: vec![],
            }],
        };
        assert_eq!(TreeNode::ui_fields(), ["label", "children"]);
        let projected = tree.to_ui_value().unwrap();
        assert_eq!(
            projected,
            build_ui_object([
                ("label", UiValue::from("root")),
                (
                    "children",
                    UiValue::from(vec![build_ui_object([
                        ("label", UiValue::from("leaf")),
                        ("children", UiValue::empty_list()),
                    ])]),
                ),
            ])
        );
        let edited = build_ui_object([
            ("label", UiValue::from("root_updated")),
            (
                "children",
                UiValue::from(vec![build_ui_object([
                    ("label", UiValue::from("leaf_updated")),
                    ("children", UiValue::empty_list()),
                ])]),
            ),
        ]);
        assert!(tree.apply_ui_value(&edited));
        assert_eq!(tree.label, "root_updated");
        assert_eq!(tree.children[0].label, "leaf_updated");

        let constructed = ConstructibleTree::from_ui_value(&edited).unwrap();
        assert_eq!(constructed.label, "root_updated");
        assert_eq!(constructed.children[0].label, "leaf_updated");

        let mut generic = GenericTree {
            value: 10_i32,
            children: vec![GenericTree {
                value: 20_i32,
                children: vec![],
            }],
        };
        assert!(generic.set_ui_field(
            "children",
            &UiValue::from(vec![build_ui_object([
                ("value", UiValue::I64(99)),
                ("children", UiValue::empty_list()),
            ])]),
        ));
        assert_eq!(generic.children[0].value, 99);
    }

    #[test]
    fn nested_option_preserves_some_none_on_unrelated_row_edits() {
        #[derive(Debug, PartialEq, Eq, UiBindable)]
        struct Row {
            score: i32,
            nested: Option<Option<i32>>,
            raw: Option<UiValue>,
        }

        let mut rows = vec![Row {
            score: 10,
            nested: Some(None),
            raw: Some(UiValue::Null),
        }];
        let mut encoded = super::UiField::to_ui_value(&rows).unwrap();
        let UiValue::List(list) = &mut encoded else {
            unreachable!()
        };
        let UiValue::Object(obj) = &mut std::sync::Arc::make_mut(list)[0] else {
            unreachable!()
        };
        std::sync::Arc::make_mut(obj).insert("score".into(), UiValue::I64(42));
        assert!(super::UiField::apply_ui_value(&mut rows, &encoded));
        assert_eq!(rows[0].score, 42);
        assert_eq!(rows[0].nested, Some(None));
        assert_eq!(rows[0].raw, Some(UiValue::Null));

        // Direct transitions still work as expected.
        assert!(rows[0].set_ui_field("nested", &UiValue::I64(7)));
        assert_eq!(rows[0].nested, Some(Some(7)));
        assert!(rows[0].set_ui_field("nested", &UiValue::Null));
        assert_eq!(rows[0].nested, None);
        assert!(rows[0].set_ui_field("nested", &UiValue::I64(11)));
        assert_eq!(rows[0].nested, Some(Some(11)));
    }

    #[test]
    fn aggregate_apply_rolls_back_when_a_nested_manual_impl_breaks_its_two_pass_contract() {
        #[derive(Debug, PartialEq, Eq)]
        struct LyingField {
            value: i32,
            reject_apply: bool,
        }

        impl UiBindable for LyingField {
            const FIELDS: &'static [&'static str] = &["value"];

            fn ui_field(&self, field: &str) -> Option<UiValue> {
                (field == "value").then_some(UiValue::I64(i64::from(self.value)))
            }

            fn to_ui_value(&self) -> Option<UiValue> {
                Some(UiValue::I64(i64::from(self.value)))
            }

            fn can_apply_ui_value(&self, value: &UiValue) -> bool {
                matches!(value, UiValue::I64(_))
            }

            fn apply_ui_value(&mut self, value: &UiValue) -> bool {
                let UiValue::I64(next) = value else {
                    return false;
                };
                let Ok(next) = i32::try_from(*next) else {
                    return false;
                };
                if self.reject_apply {
                    self.value = next;
                    return false;
                }
                self.value = next;
                true
            }
        }

        #[derive(Debug, PartialEq, Eq, UiBindable)]
        struct Mixed {
            first: i32,
            lying: LyingField,
            third: String,
        }

        let mut mixed = Mixed {
            first: 1,
            lying: LyingField {
                value: 2,
                reject_apply: true,
            },
            third: "keep".into(),
        };
        let payload = build_ui_object([
            ("first", UiValue::I64(99)),
            ("lying", UiValue::I64(88)),
            ("third", UiValue::from("mutated")),
        ]);
        assert!(!mixed.apply_ui_value(&payload));
        assert_eq!(mixed.first, 1);
        assert_eq!(mixed.lying.value, 2);
        assert_eq!(mixed.third, "keep");

        // Also verify `Vec` rolls back earlier valid elements if a later element fails apply.
        let mut items = vec![
            Mixed {
                first: 10,
                lying: LyingField {
                    value: 20,
                    reject_apply: false,
                },
                third: "a".into(),
            },
            Mixed {
                first: 30,
                lying: LyingField {
                    value: 40,
                    reject_apply: true,
                },
                third: "b".into(),
            },
        ];
        let list_payload = UiValue::from(vec![
            build_ui_object([
                ("first", UiValue::I64(11)),
                ("lying", UiValue::I64(22)),
                ("third", UiValue::from("changed")),
            ]),
            payload,
        ]);
        assert!(!super::UiField::apply_ui_value(&mut items, &list_payload));
        assert_eq!(items[0].first, 10);
        assert_eq!(items[0].lying.value, 20);
        assert_eq!(items[0].third, "a");
        assert_eq!(items[1].first, 30);
        assert_eq!(items[1].lying.value, 40);
        assert_eq!(items[1].third, "b");
    }

    #[test]
    fn const_generic_and_nested_fixed_arrays_compile_and_round_trip() {
        #[derive(Debug, PartialEq, Eq, UiBindable, UiFromValue)]
        struct ConstSized<const VALUES: usize, const COUNTS: usize> {
            values: [u8; VALUES],
            counts: [i32; COUNTS],
        }

        let mut sized = ConstSized {
            values: [1, 2],
            counts: [10],
        };
        let encoded = sized.to_ui_value().unwrap();
        assert_eq!(
            ConstSized::<2, 1>::from_ui_value(&encoded),
            Some(ConstSized {
                values: [1, 2],
                counts: [10],
            })
        );
        assert!(sized.set_ui_field(
            "values",
            &UiValue::from(vec![UiValue::I64(7), UiValue::I64(8)]),
        ));
        assert_eq!(sized.values, [7, 8]);

        #[derive(Debug, PartialEq, UiBindable, UiFromValue)]
        struct MatrixModel {
            corners: [[f32; 3]; 8],
            grid: [[i32; 2]; 2],
            optional_pairs: Option<[[f32; 2]; 2]>,
        }

        let mut model = MatrixModel {
            corners: [[0.0, 1.0, 2.0]; 8],
            grid: [[1, 2], [3, 4]],
            optional_pairs: None,
        };
        assert_eq!(
            MatrixModel::ui_fields(),
            ["corners", "grid", "optional_pairs"]
        );
        let corners_val = model.ui_field("corners").unwrap();
        let UiValue::List(corner_items) = &corners_val else {
            panic!("expected list of Vec3");
        };
        assert_eq!(corner_items.len(), 8);
        assert_eq!(corner_items[0], UiValue::Vec3([0.0, 1.0, 2.0]));

        let mut updated_corners = vec![UiValue::Vec3([0.0, 1.0, 2.0]); 8];
        updated_corners[7] = UiValue::Vec3([9.0, 8.0, 7.0]);
        assert!(model.set_ui_field("corners", &UiValue::from(updated_corners)));
        assert_eq!(model.corners[7], [9.0, 8.0, 7.0]);

        let updated_grid = UiValue::from(vec![
            UiValue::from(vec![UiValue::I64(5), UiValue::I64(6)]),
            UiValue::from(vec![UiValue::I64(7), UiValue::I64(8)]),
        ]);
        assert!(model.set_ui_field("grid", &updated_grid));
        assert_eq!(model.grid, [[5, 6], [7, 8]]);

        let pairs_val = UiValue::from(vec![UiValue::Vec2([1.0, 2.0]), UiValue::Vec2([3.0, 4.0])]);
        assert!(model.set_ui_field("optional_pairs", &pairs_val));
        assert_eq!(model.optional_pairs, Some([[1.0, 2.0], [3.0, 4.0]]));

        let full = model.to_ui_value().unwrap();
        assert_eq!(MatrixModel::from_ui_value(&full), Some(model));
    }
}
