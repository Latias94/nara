//! Edit a complete policy in one text draft so both dynamic bounds change atomically.
use nara_reflect::{ComponentValue, ComponentValueShape, SchemaValue};
use nara_render_3d::{RenderScalePolicy as Scale, UpscalerPreference as Backend};

pub(super) enum Policy {
    Scale,
    Backend,
}
pub(super) fn kind(shape: &ComponentValueShape) -> Option<Policy> {
    if !matches!(shape, ComponentValueShape::Enum { .. }) {
        return None;
    }
    if Scale::value_shape().ok().as_ref() == Some(shape) {
        Some(Policy::Scale)
    } else if Backend::value_shape().ok().as_ref() == Some(shape) {
        Some(Policy::Backend)
    } else {
        None
    }
}
impl Policy {
    pub(super) fn hint(&self) -> &'static str {
        match self {
            Self::Scale => " · Native / Fixed(scale) / Dynamic(min, max)",
            Self::Backend => " · Builtin / Spatial / External(id)",
        }
    }
    pub(super) fn format(&self, v: &ComponentValue) -> String {
        match self {
            Self::Scale => match Scale::decode(v.into(), "scale") {
                Ok(Scale::Native) => "Native".into(),
                Ok(Scale::Fixed(s)) => format!("Fixed({s})"),
                Ok(Scale::Dynamic { min, max }) => format!("Dynamic({min}, {max})"),
                Err(_) => String::new(),
            },
            Self::Backend => match Backend::decode(v.into(), "backend") {
                Ok(Backend::Spatial) => "Spatial".into(),
                Ok(Backend::Builtin) => "Builtin".into(),
                Ok(Backend::External(id)) => format!("External({id})"),
                Err(_) => String::new(),
            },
        }
    }
    pub(super) fn parse(&self, text: &str) -> Result<ComponentValue, String> {
        let invalid = || format!("Expected {}", self.hint().trim_start_matches(" · "));
        let text = text.trim();
        let (name, args) = match text.split_once('(') {
            Some((name, args)) => (
                name.trim(),
                Some(args.strip_suffix(')').ok_or_else(invalid)?.trim()),
            ),
            None => (text, None),
        };
        let value = match self {
            Self::Scale => {
                let scale = match (name, args) {
                    ("Native", None) => Scale::Native,
                    ("Fixed", s) => {
                        Scale::Fixed(s.unwrap_or("0.75").parse().map_err(|_| invalid())?)
                    }
                    ("Dynamic", s) => {
                        let (min, max) =
                            s.unwrap_or("0.5,1").split_once(',').ok_or_else(invalid)?;
                        Scale::Dynamic {
                            min: min.trim().parse().map_err(|_| invalid())?,
                            max: max.trim().parse().map_err(|_| invalid())?,
                        }
                    }
                    _ => return Err(invalid()),
                };
                scale.validate().and_then(|()| scale.encode())
            }
            Self::Backend => match (name, args) {
                ("Builtin", None) => Backend::Builtin,
                ("Spatial", None) => Backend::Spatial,
                ("External", s) => {
                    Backend::External(s.unwrap_or("0").parse().map_err(|_| invalid())?)
                }
                _ => return Err(invalid()),
            }
            .encode(),
        };
        value.map_err(|e| e.to_string())
    }
}
