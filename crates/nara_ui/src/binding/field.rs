use std::{borrow::Cow, sync::Arc};

use fret_data::UiValueCodec;

use super::{UiBindable, UiValue};

/// Field operations shared by derived bindings and their nested leaves.
pub trait UiField {
    fn collect_paths(name: &'static str, paths: &mut Vec<Cow<'static, str>>) {
        paths.push(Cow::Borrowed(name));
    }

    fn read(&self, child: &str) -> Option<UiValue>;

    fn write(&mut self, child: &str, value: &UiValue) -> bool;
}

impl<T: UiBindable> UiField for T {
    fn collect_paths(name: &'static str, paths: &mut Vec<Cow<'static, str>>) {
        paths.extend(
            T::ui_fields()
                .into_iter()
                .map(|child| Cow::Owned(format!("{name}.{child}"))),
        );
    }

    fn read(&self, child: &str) -> Option<UiValue> {
        self.ui_field(child)
    }

    fn write(&mut self, child: &str, value: &UiValue) -> bool {
        self.set_ui_field(child, value)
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
