//! Compact stop lists use the Inspector's existing draft, validation and Undo transaction.
use nara_core::Color;
use nara_reflect::{ComponentValue, ComponentValueShape, SchemaValue};
use nara_render_data::{ParticleColorStop2d, ParticleSizeStop2d};

use super::color::ColorSeed;

#[derive(Clone, Copy)]
pub(super) enum Stops {
    Size,
    Color,
}

pub(super) fn kind(shape: &ComponentValueShape) -> Option<Stops> {
    let ComponentValueShape::Optional { value } = shape else {
        return None;
    };
    let ComponentValueShape::List { item } = value.as_ref() else {
        return None;
    };
    if ParticleSizeStop2d::value_shape().ok().as_ref() == Some(item.as_ref()) {
        Some(Stops::Size)
    } else if ParticleColorStop2d::value_shape().ok().as_ref() == Some(item.as_ref()) {
        Some(Stops::Color)
    } else {
        None
    }
}

impl Stops {
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::Size => " · t:size",
            Self::Color => " · t:RGBA",
        }
    }

    pub(super) fn format(self, value: &ComponentValue) -> String {
        let ComponentValue::List(items) = value else {
            return String::new();
        };
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            let part = match self {
                Self::Size => ParticleSizeStop2d::decode(item.into(), "size_stops")
                    .map(|stop| format!("{}:{}", stop.position, stop.size)),
                Self::Color => {
                    ParticleColorStop2d::decode(item.into(), "color_stops").map(|stop| {
                        // Linear float text preserves HDR channels and sub-byte alpha on edits.
                        let Color { r, g, b, a } = stop.color;
                        format!("{}:{r},{g},{b},{a}", stop.position)
                    })
                }
            };
            let Ok(part) = part else {
                return super::format_compact(value);
            };
            parts.push(part);
        }
        parts.join("; ")
    }

    pub(super) fn parse(self, text: &str) -> Result<ComponentValue, String> {
        if text.trim().is_empty() {
            return Ok(ComponentValue::Null);
        }
        let mut previous = -1.0;
        let mut items = Vec::new();
        for stop in text.split(';') {
            let (time, value) = stop
                .split_once(':')
                .ok_or("Enter time:value pairs separated by semicolons")?;
            let position = number(time)?;
            if !(0.0..=1.0).contains(&position) || position <= previous {
                return Err("Stop times must increase from 0 to 1".into());
            }
            previous = position;
            let item = match self {
                Self::Size => {
                    let size = number(value)?;
                    if size < 0.0 {
                        return Err("Size cannot be negative".into());
                    }
                    ParticleSizeStop2d { position, size }.encode()
                }
                Self::Color => ParticleColorStop2d {
                    position,
                    color: color(value.trim())?,
                }
                .encode(),
            };
            items.push(item.map_err(|error| error.to_string())?);
        }
        Ok(ComponentValue::List(items))
    }
}

fn number(text: &str) -> Result<f32, String> {
    text.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| "Enter a finite stop value".into())
}

fn color(text: &str) -> Result<Color, String> {
    if text.starts_with('#') {
        let encoded = ColorSeed::default().parse_hex_or_rgba(text)?;
        return Color::decode((&encoded).into(), "color").map_err(|error| error.to_string());
    }
    let channels = text.split(',').map(number).collect::<Result<Vec<_>, _>>()?;
    let &[r, g, b, a] = channels.as_slice() else {
        return Err("Enter linear r,g,b,a or an sRGB #RRGGBBAA color".into());
    };
    if !(0.0..=1.0).contains(&a) {
        return Err("Alpha must be between 0 and 1".into());
    }
    Ok(Color { r, g, b, a })
}

#[test]
fn reflected_stops_round_trip_and_reject_invalid_curves() {
    for (shape, text) in [
        (
            Option::<Vec<ParticleSizeStop2d>>::value_shape().unwrap(),
            "0:2; 1:0",
        ),
        (
            Option::<Vec<ParticleColorStop2d>>::value_shape().unwrap(),
            "0:#FF000080; 1:4,0,0.25,0.125",
        ),
    ] {
        let value = super::parse_field_text(&shape, text).unwrap();
        shape.validate_value(&value).unwrap();
        let formatted = super::format_field_text(&shape, &value);
        assert_eq!(super::parse_field_text(&shape, &formatted).unwrap(), value);
        assert_eq!(
            super::parse_field_text(&shape, "").unwrap(),
            ComponentValue::Null
        );
    }
    for bad in ["0:1; 0:2", "1:1; 0:2", "NaN:3", "0:-1", "2:3"] {
        assert!(Stops::Size.parse(bad).is_err());
    }
    assert!(Stops::Color.parse("0:1,0,0,2").is_err());
}

#[test]
fn particle_stop_drafts_commit_together_and_undo_together() {
    use fret_data::DataStore;
    use nara_core::EntityUuid;
    use nara_editor_core::EditorCommand;
    use nara_render_data::ParticleEmitter2d;
    use nara_scene::authoring::SceneEntity;

    let (_project, mut ws) = crate::workspace::fixture();
    let id = EntityUuid::try_random().unwrap();
    let mut entity = SceneEntity::new(id, "Emitter");
    entity.set(&ParticleEmitter2d::default()).unwrap();
    assert!(ws.apply(EditorCommand::Create(entity)));
    ws.select([id]);
    let before = ws.session().document().scene().clone();
    let mut panel = super::InspectorPanel::default();
    let mut store = DataStore::new();
    super::InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, true);
    for (field, text) in [
        ("size_stops", "0:2; 1:0"),
        ("color_stops", "0:#FF0000; 1:2,0,0,0"),
    ] {
        let binding = panel
            .fields
            .iter()
            .find(|(key, _)| key.ends_with(field))
            .unwrap()
            .1
            .clone();
        assert!(!binding.read_only);
        panel.record_text(&mut store, Some(&binding), Some(text));
    }
    assert!(panel.apply_pending_drafts(&mut store, &mut ws));
    let after = ws.session().document().scene();
    let emitter = after.entities.iter().find(|row| row.id == id).unwrap();
    let config = emitter
        .typed::<ParticleEmitter2d>()
        .unwrap()
        .unwrap()
        .config;
    assert_eq!(config.size_stops.unwrap()[0].size, 2.0);
    assert_eq!(config.color_stops.unwrap()[1].color.r, 2.0);
    assert!(ws.undo());
    assert_eq!(ws.session().document().scene(), &before);
}
