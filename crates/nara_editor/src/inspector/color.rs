use fret_render::Color;
use nara_reflect::ComponentValue;

const CHANNELS: [&str; 4] = ["r", "g", "b", "a"];

#[derive(Clone, Copy, Debug)]
pub(crate) struct ColorSeed(Option<[f64; 4]>);

impl ColorSeed {
    pub fn admit(
        values: &[Option<ComponentValue>],
        shared: Option<&ComponentValue>,
    ) -> Option<Self> {
        values
            .iter()
            .flatten()
            .all(|value| unit_channels(value).is_some())
            .then(|| Self(shared.and_then(unit_channels)))
    }

    pub fn display_color(self) -> Color {
        let [r, g, b, a] = self.0.map_or([0.5, 0.5, 0.5, 1.0], |[r, g, b, a]| {
            [r as f32, g as f32, b as f32, a as f32]
        });
        Color::from_linear(r, g, b, a)
    }

    pub fn format_hex_srgb(self) -> String {
        let [r, g, b, a] = self.0.map_or([0.5, 0.5, 0.5, 1.0], |[r, g, b, a]| {
            [encode_srgb(r), encode_srgb(g), encode_srgb(b), a as f32]
        });
        format!(
            "#{:02X}{:02X}{:02X}{:02X}",
            (r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (a.clamp(0.0, 1.0) * 255.0).round() as u8,
        )
    }

    pub fn parse_hex_or_rgba(self, text: &str) -> Result<ComponentValue, String> {
        let trimmed = text.trim();
        let channels = if let Some(hex) = trimmed.strip_prefix('#') {
            parse_hex_srgb(hex)?
        } else {
            let parts: Vec<f32> = trimmed
                .split(',')
                .map(|part| {
                    part.trim()
                        .parse::<f32>()
                        .map_err(|_| "Expected #RRGGBB, #RRGGBBAA, or r,g,b,a (0..1)".to_owned())
                })
                .collect::<Result<_, _>>()?;
            match parts.as_slice() {
                [r, g, b] => [*r, *g, *b, 1.0],
                [r, g, b, a] => [*r, *g, *b, *a],
                _ => {
                    return Err(
                        "Expected #RRGGBB, #RRGGBBAA, or 3–4 comma-separated sRGB channels in 0..1"
                            .into(),
                    );
                }
            }
        };
        self.value(channels)
    }

    pub fn value(self, channels: [f32; 4]) -> Result<ComponentValue, String> {
        if !channels
            .iter()
            .all(|channel| channel.is_finite() && (0.0..=1.0).contains(channel))
        {
            return Err("Color channels must be finite values in the 0–1 range.".into());
        }
        let original_display = self
            .0
            .map(|[r, g, b, a]| [encode_srgb(r), encode_srgb(g), encode_srgb(b), a as f32]);
        CHANNELS
            .into_iter()
            .zip(channels)
            .enumerate()
            .map(|(index, (name, channel))| {
                let linear = match (self.0, original_display) {
                    (Some(original), Some(display)) if channel == display[index] => original[index],
                    _ if name == "a" => f64::from(channel),
                    _ => decode_srgb(f64::from(channel)),
                };
                ComponentValue::f64(linear).map(|value| (name.to_owned(), value))
            })
            .collect::<Result<_, _>>()
            .map(ComponentValue::Map)
            .map_err(|error| error.to_string())
    }
}

fn parse_hex_srgb(hex: &str) -> Result<[f32; 4], String> {
    let parse_byte = |slice: &str| {
        u8::from_str_radix(slice, 16)
            .map(|v| f32::from(v) / 255.0)
            .map_err(|_| "Invalid hex color byte".to_owned())
    };
    match hex.len() {
        6 => Ok([
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
            1.0,
        ]),
        8 => Ok([
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
            parse_byte(&hex[6..8])?,
        ]),
        _ => Err("Hex colors must be #RRGGBB or #RRGGBBAA".into()),
    }
}

fn unit_channels(value: &ComponentValue) -> Option<[f64; 4]> {
    let channel = |name| {
        value
            .get(name)?
            .as_f64()
            .filter(|channel| (0.0..=1.0).contains(channel))
    };
    Some([channel("r")?, channel("g")?, channel("b")?, channel("a")?])
}

fn encode_srgb(value: f64) -> f32 {
    (if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }) as f32
}

fn decode_srgb(value: f64) -> f64 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}
