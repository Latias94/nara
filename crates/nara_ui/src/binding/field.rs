use std::{borrow::Cow, sync::Arc};

use fret_data::UiValueCodec;

use super::{UiBindable, UiValue};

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

    /// Constructs a new instance from a whole [`UiValue`] when supported.
    fn from_ui_value(_value: &UiValue) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    /// Whether omitting this field from a [`UiValue::Object`] is valid (true for `Option<T>`).
    fn accepts_missing_ui_value() -> bool {
        false
    }

    /// Applies an omitted object field (resets `Option<T>` to `None`).
    fn apply_missing_ui_value(&mut self) -> bool {
        false
    }

    /// Constructs a value for an omitted object field (returns `Some(None)` for `Option<T>`).
    fn from_missing_ui_value() -> Option<Self>
    where
        Self: Sized,
    {
        None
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

    fn from_ui_value(value: &UiValue) -> Option<Self>
    where
        Self: Sized,
    {
        UiBindable::from_ui_value(value)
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
                Self::from_ui_value(value).is_some()
            }

            fn apply_ui_value(&mut self, value: &UiValue) -> bool {
                accept(self, Self::from_ui_value(value))
            }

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

    fn from_ui_value(value: &UiValue) -> Option<Self> {
        Some(value.clone())
    }
}

impl<T: UiField> UiField for Option<T> {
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
            Some(current) => current.can_apply_ui_value(value),
            None => T::from_ui_value(value).is_some(),
        }
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        if matches!(value, UiValue::Null) {
            *self = None;
            return true;
        }
        match self {
            Some(current) => current.apply_ui_value(value),
            None => {
                let Some(created) = T::from_ui_value(value) else {
                    return false;
                };
                *self = Some(created);
                true
            }
        }
    }

    fn from_ui_value(value: &UiValue) -> Option<Self> {
        if matches!(value, UiValue::Null) {
            Some(None)
        } else {
            T::from_ui_value(value).map(Some)
        }
    }

    fn accepts_missing_ui_value() -> bool {
        true
    }

    fn apply_missing_ui_value(&mut self) -> bool {
        *self = None;
        true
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
    let mut accepted = true;
    for (slot, item) in slice.iter_mut().zip(items) {
        accepted &= slot.apply_ui_value(item);
    }
    accepted
}

fn decode_vec_from_list<T: UiField>(items: &[UiValue]) -> Option<Vec<T>> {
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
        let Some(items) = value.as_list() else {
            return false;
        };
        if items.len() == self.len() {
            slice_can_apply_in_place(self, items)
        } else {
            items.iter().all(|item| T::from_ui_value(item).is_some())
        }
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        let Some(items) = value.as_list() else {
            return false;
        };
        if items.len() == self.len() {
            slice_apply_in_place(self, items)
        } else if let Some(replacement) = decode_vec_from_list(items) {
            *self = replacement;
            true
        } else {
            false
        }
    }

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
        let Some(items) = value.as_list() else {
            return false;
        };
        if items.len() == self.len() {
            slice_can_apply_in_place(self, items)
        } else {
            items.iter().all(|item| T::from_ui_value(item).is_some())
        }
    }

    fn apply_ui_value(&mut self, value: &UiValue) -> bool {
        let Some(items) = value.as_list() else {
            return false;
        };
        if items.len() == self.len() {
            slice_apply_in_place(self, items)
        } else if let Some(replacement) = decode_vec_from_list(items) {
            *self = replacement.into_boxed_slice();
            true
        } else {
            false
        }
    }

    fn from_ui_value(value: &UiValue) -> Option<Self> {
        decode_vec_from_list(value.as_list()?).map(Vec::into_boxed_slice)
    }
}

macro_rules! fixed_array_field {
    ($ty:ty $(, $($generics:tt)+)?) => {
        impl<$($($generics)+,)? const N: usize> UiField for [$ty; N] {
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

            fn from_ui_value(value: &UiValue) -> Option<Self> {
                let items = value.as_list()?;
                if items.len() != N {
                    return None;
                }
                decode_vec_from_list(items)?.try_into().ok()
            }
        }
    };
}

// Keep `[f32; 2]`, `[f32; 3]`, and `[f32; 4]` as vector leaves while supporting fixed arrays
// of bindable records, containers, and all other leaf types.
fixed_array_field!(T, T: UiBindable);
fixed_array_field!(Option<T>, T: UiField);
fixed_array_field!(Vec<T>, T: UiField);
fixed_array_field!(Box<[T]>, T: UiField);
fixed_array_field!(bool);
fixed_array_field!(i8);
fixed_array_field!(i16);
fixed_array_field!(i32);
fixed_array_field!(i64);
fixed_array_field!(isize);
fixed_array_field!(u8);
fixed_array_field!(u16);
fixed_array_field!(u32);
fixed_array_field!(u64);
fixed_array_field!(usize);
fixed_array_field!(f64);
fixed_array_field!(String);
fixed_array_field!(Arc<str>);
fixed_array_field!(UiValue);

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

#[cfg(test)]
mod collection_and_record_tests {
    use super::{UiBindable, UiValue, build_ui_object};

    // Intentionally omits `Default` and `Clone` to prove zero reliance on either.
    #[derive(Debug, PartialEq, Eq, UiBindable)]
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
        cached_selected: Option<RowWithSkip>,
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
                "cached_selected",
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
            cached_selected: Some(RowWithSkip {
                id: "sel".into(),
                cost: 5,
                secret_tag: 0xBEEF,
            }),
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

        // Fixed array and boxed slice round-trip.
        assert!(model.set_ui_field(
            "fixed_skills",
            &UiValue::from(vec![
                build_ui_object([("id", UiValue::from("slash")), ("cost", UiValue::I64(4))]),
                build_ui_object([("id", UiValue::from("parry")), ("cost", UiValue::I64(1))]),
            ]),
        ));
        assert_eq!(model.fixed_skills[0].cost, 4);
        assert_eq!(model.fixed_skills[1].id, "parry");
        // Wrong length on fixed array is rejected without mutation.
        assert!(!model.set_ui_field(
            "fixed_skills",
            &UiValue::from(vec![build_ui_object([
                ("id", UiValue::from("only_one")),
                ("cost", UiValue::I64(1)),
            ])]),
        ));
        assert_eq!(model.fixed_skills[0].id, "slash");

        // Box<[String]> supports both same-length and length-changing replacement.
        assert!(model.set_ui_field("boxed_tags", &UiValue::from(vec![UiValue::from("solo")]),));
        assert_eq!(model.boxed_tags.as_ref(), ["solo"]);

        // Structs with `#[ui(skip)]` support in-place updates while preserving skipped fields,
        // and cleanly reject construction / length-changing writes.
        assert!(model.set_ui_field(
            "cached_rows",
            &UiValue::from(vec![build_ui_object([
                ("id", UiValue::from("r1")),
                ("cost", UiValue::I64(9)),
            ])]),
        ));
        assert_eq!(model.cached_rows[0].cost, 9);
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

        // `Option<RowWithSkip>`: Some -> Some in-place preserves skipped field; Some -> None works;
        // None -> Some rejects cleanly without fabricating skipped fields.
        assert!(model.set_ui_field(
            "cached_selected",
            &build_ui_object([("id", UiValue::from("sel2")), ("cost", UiValue::I64(8))]),
        ));
        assert_eq!(
            model.cached_selected,
            Some(RowWithSkip {
                id: "sel2".into(),
                cost: 8,
                secret_tag: 0xBEEF,
            })
        );
        assert!(model.set_ui_field("cached_selected", &UiValue::Null));
        assert_eq!(model.cached_selected, None);
        assert!(!model.set_ui_field(
            "cached_selected",
            &build_ui_object([("id", UiValue::from("sel3")), ("cost", UiValue::I64(1))]),
        ));
        assert_eq!(model.cached_selected, None);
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
        #[derive(Debug, PartialEq, Eq, UiBindable)]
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
        assert_eq!(OnlySkipped::from_ui_value(&UiValue::empty_object()), None);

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
        assert!(nested.set_ui_field(
            "slots",
            &UiValue::from(vec![UiValue::Null, UiValue::I64(9)]),
        ));
        assert_eq!(nested.slots, vec![None, Some(9)]);
    }
}
