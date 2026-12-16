use fret_render::Color;
use nara_reflect::ComponentValue;

const CHANNELS: [&str; 4] = ["r", "g", "b", "a"];

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ColorSeed {
    original: Option<[f64; 4]>,
    common: [Option<f64>; 7],
}

impl ColorSeed {
    pub fn admit<'a>(
        mut values: impl Iterator<Item = &'a ComponentValue>,
        shared: Option<&ComponentValue>,
    ) -> Option<Self> {
        let mut common = Self::channels(unit_channels(values.next()?)?).map(Some);
        for value in values {
            for (current, channel) in common.iter_mut().zip(Self::channels(unit_channels(value)?)) {
                if *current != Some(channel) {
                    *current = None;
                }
            }
        }
        Some(Self {
            original: shared.and_then(unit_channels),
            common,
        })
    }

    pub fn display_color(self) -> Color {
        let [r, g, b, a] = self.original.map_or([0.; 4], |[r, g, b, a]| {
            [r as f32, g as f32, b as f32, a as f32]
        });
        Color::from_linear(r, g, b, a)
    }

    pub fn format_hex_srgb(self) -> String {
        let Some([r, g, b, a]) = self.original else {
            return String::new();
        };
        let [r, g, b, a] = [encode_srgb(r), encode_srgb(g), encode_srgb(b), a as f32];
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
            .original
            .map(|[r, g, b, a]| [encode_srgb(r), encode_srgb(g), encode_srgb(b), a as f32]);
        CHANNELS
            .into_iter()
            .zip(channels)
            .enumerate()
            .map(|(index, (name, channel))| {
                let linear = match (self.original, original_display) {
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
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Use hexadecimal digits".into());
    }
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

impl ColorSeed {
    fn channels([r, g, b, a]: [f64; 4]) -> [f64; 7] {
        let [r, g, b] = [r, g, b].map(|v| f64::from(encode_srgb(v)));
        let v = r.max(g).max(b);
        let delta = v - r.min(g).min(b);
        let hue = if delta == 0. {
            0.
        } else if v == r {
            ((g - b) / delta).rem_euclid(6.)
        } else if v == g {
            (b - r) / delta + 2.
        } else {
            (r - g) / delta + 4.
        };
        [
            hue * 60.,
            if v == 0. { 0. } else { delta / v },
            v,
            r,
            g,
            b,
            a,
        ]
    }

    pub(super) fn ports(self) -> [(&'static str, fret_core::UiValue); 7] {
        std::array::from_fn(|i| {
            (
                PORTS[i],
                self.common[i].map_or(fret_core::UiValue::Null, fret_core::UiValue::F64),
            )
        })
    }

    pub(super) fn change(
        self,
        channel: &str,
        next: impl FnOnce(f64) -> Result<f64, String>,
    ) -> Result<ComponentValue, String> {
        let mut values = Self::channels(self.original.ok_or("A color baseline is required")?);
        let i = PORTS
            .iter()
            .position(|&p| p == channel)
            .ok_or("Unknown color channel")?;
        values[i] = next(values[i])?.clamp(0., if i == 0 { 360. } else { 1. });
        let [h, s, v, r, g, b, a] = values;
        let rgb = if i < 3 {
            [5., 3., 1.].map(|n| {
                let k = (n + h / 60.).rem_euclid(6.);
                v - v * s * k.min(4. - k).clamp(0., 1.)
            })
        } else {
            [r, g, b]
        };
        self.value([rgb[0] as f32, rgb[1] as f32, rgb[2] as f32, a as f32])
    }
}
const PORTS: [&str; 7] = ["hue", "saturation", "tone", "red", "green", "blue", "alpha"];

#[cfg(test)]
#[test]
fn mixed_channels_keep_common_alpha_and_individual_baselines() {
    use fret_core::UiValue;
    let colors = [0.2, 0.6].map(|red| ColorSeed::default().value([red, 0., 1., 0.5]).unwrap());
    let mixed = ColorSeed::admit(colors.iter(), None).unwrap();
    assert_eq!(mixed.ports()[3].1, UiValue::Null);
    assert_eq!(mixed.ports()[6].1, UiValue::F64(0.5));
    assert!(mixed.format_hex_srgb().is_empty());
    for (color, expected) in colors.iter().zip([0.3, 0.7]) {
        let seed = ColorSeed::admit([color].into_iter(), Some(color)).unwrap();
        let next = seed.change("red", |value| Ok(value + 0.1)).unwrap();
        assert!((ColorSeed::channels(unit_channels(&next).unwrap())[3] - expected).abs() < 1e-6);
        assert_eq!(next.get("a"), color.get("a"));
    }
}

#[cfg(test)]
#[test]
fn hex_rejects_signs_and_non_ascii_digits() {
    for text in ["#+A0000", "#00+F00FF", "#你你"] {
        assert!(ColorSeed::default().parse_hex_or_rgba(text).is_err());
    }
}
