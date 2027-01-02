//! Lightweight `vertical-rl` East Asian vertical text layout for title cards, character
//! nameplates, and seal sidebars (e.g. `張遼 · 文遠`, `建安十三年 · 赤壁`).
#![forbid(unsafe_code)]

use std::f32::consts::FRAC_PI_2;

use fret_render::{Color, DrawCmd, DrawList, FontScope, GlyphKey, PositionedGlyph, Rect};
use nara_core::Mat4;
use skrifa::{
    FontRef, GlyphId, MetadataProvider,
    instance::{LocationRef, Size},
};

use crate::FontFace;

/// Controls how horizontal punctuation is adapted for vertical columns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VerticalPunctuationMode {
    /// Substitutes CJK vertical presentation forms (`「` -> `﹁`, `《` -> `︽`, `—` -> `︱`, etc.)
    /// when available and centers middle dots (`·`/`・`).
    #[default]
    VerticalPresentationForms,
    /// Preserves source codepoints and rotates horizontal brackets/dashes 90° clockwise.
    RotateOnly,
}

/// Mapping rule describing how one character is presented in a vertical column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerticalPunctuationRule {
    /// Preferred vertical presentation character (equals input when upright or rotated-only).
    pub vertical_char: char,
    /// Clockwise rotation in radians when rendered using the original horizontal glyph.
    pub fallback_rotation_rad: f32,
    /// Whether the glyph should be optically centered inside the column (e.g. `·`, `・`).
    pub centered: bool,
    /// Whether `vertical_char` is a distinct CJK vertical presentation form.
    pub has_vertical_form: bool,
}

/// Looks up the deterministic CJK vertical punctuation normalization rule for `ch`.
#[must_use]
pub const fn map_vertical_punctuation(ch: char) -> VerticalPunctuationRule {
    match ch {
        '·' | '・' | '•' | '‧' => VerticalPunctuationRule {
            vertical_char: ch,
            fallback_rotation_rad: 0.0,
            centered: true,
            has_vertical_form: false,
        },
        '「' => VerticalPunctuationRule {
            vertical_char: '﹁',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '」' => VerticalPunctuationRule {
            vertical_char: '﹂',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '『' => VerticalPunctuationRule {
            vertical_char: '﹃',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '』' => VerticalPunctuationRule {
            vertical_char: '﹄',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '《' => VerticalPunctuationRule {
            vertical_char: '︽',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '》' => VerticalPunctuationRule {
            vertical_char: '︾',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '〈' => VerticalPunctuationRule {
            vertical_char: '︿',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '〉' => VerticalPunctuationRule {
            vertical_char: '﹀',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '（' | '(' => VerticalPunctuationRule {
            vertical_char: '︵',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '）' | ')' => VerticalPunctuationRule {
            vertical_char: '︶',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '【' => VerticalPunctuationRule {
            vertical_char: '︻',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '】' => VerticalPunctuationRule {
            vertical_char: '︼',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '〔' | '[' => VerticalPunctuationRule {
            vertical_char: '︹',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '〕' | ']' => VerticalPunctuationRule {
            vertical_char: '︺',
            fallback_rotation_rad: FRAC_PI_2,
            centered: false,
            has_vertical_form: true,
        },
        '—' | '―' => VerticalPunctuationRule {
            vertical_char: '︱',
            fallback_rotation_rad: FRAC_PI_2,
            centered: true,
            has_vertical_form: true,
        },
        '–' => VerticalPunctuationRule {
            vertical_char: '︲',
            fallback_rotation_rad: FRAC_PI_2,
            centered: true,
            has_vertical_form: true,
        },
        '…' => VerticalPunctuationRule {
            vertical_char: '︙',
            fallback_rotation_rad: FRAC_PI_2,
            centered: true,
            has_vertical_form: true,
        },
        '：' => VerticalPunctuationRule {
            vertical_char: '︰',
            fallback_rotation_rad: 0.0,
            centered: true,
            has_vertical_form: true,
        },
        '；' => VerticalPunctuationRule {
            vertical_char: '︔',
            fallback_rotation_rad: 0.0,
            centered: false,
            has_vertical_form: true,
        },
        '，' => VerticalPunctuationRule {
            vertical_char: '︐',
            fallback_rotation_rad: 0.0,
            centered: false,
            has_vertical_form: true,
        },
        '、' => VerticalPunctuationRule {
            vertical_char: '︑',
            fallback_rotation_rad: 0.0,
            centered: false,
            has_vertical_form: true,
        },
        '。' => VerticalPunctuationRule {
            vertical_char: '︒',
            fallback_rotation_rad: 0.0,
            centered: false,
            has_vertical_form: true,
        },
        '！' => VerticalPunctuationRule {
            vertical_char: '︕',
            fallback_rotation_rad: 0.0,
            centered: true,
            has_vertical_form: true,
        },
        '？' => VerticalPunctuationRule {
            vertical_char: '︖',
            fallback_rotation_rad: 0.0,
            centered: true,
            has_vertical_form: true,
        },
        '-' | '~' | '～' | '=' => VerticalPunctuationRule {
            vertical_char: ch,
            fallback_rotation_rad: FRAC_PI_2,
            centered: true,
            has_vertical_form: false,
        },
        _ => VerticalPunctuationRule {
            vertical_char: ch,
            fallback_rotation_rad: 0.0,
            centered: false,
            has_vertical_form: false,
        },
    }
}

/// Metrics and wrapping options for vertical right-to-left Chinese text columns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VerticalTextStyle {
    /// Logical font size in pixels.
    pub font_size: f32,
    /// Vertical center-to-center step between consecutive glyphs in a column.
    /// Non-positive values default to `font_size * 1.12`.
    pub char_advance: f32,
    /// Horizontal step between adjacent columns (right-to-left).
    /// Non-positive values default to `font_size * 1.45`.
    pub column_advance: f32,
    /// Optional column height ceiling triggering automatic wrap to the next column to the left.
    pub max_column_height: Option<f32>,
    /// Punctuation normalization strategy.
    pub punctuation_mode: VerticalPunctuationMode,
    /// Outer margin added on all four sides of the layout bounding box.
    pub padding: f32,
}

impl Default for VerticalTextStyle {
    fn default() -> Self {
        Self::new(24.0)
    }
}

impl VerticalTextStyle {
    #[must_use]
    pub fn new(font_size: f32) -> Self {
        let size = if font_size.is_finite() && font_size > 0.0 {
            font_size
        } else {
            24.0
        };
        Self {
            font_size: size,
            char_advance: size * 1.12,
            column_advance: size * 1.45,
            max_column_height: None,
            punctuation_mode: VerticalPunctuationMode::VerticalPresentationForms,
            padding: 0.0,
        }
    }

    #[must_use]
    pub fn with_char_advance(mut self, advance: f32) -> Self {
        self.char_advance = advance;
        self
    }

    #[must_use]
    pub fn with_column_advance(mut self, advance: f32) -> Self {
        self.column_advance = advance;
        self
    }

    #[must_use]
    pub fn with_max_column_height(mut self, height: f32) -> Self {
        self.max_column_height = Some(height);
        self
    }

    #[must_use]
    pub fn with_punctuation_mode(mut self, mode: VerticalPunctuationMode) -> Self {
        self.punctuation_mode = mode;
        self
    }

    #[must_use]
    pub fn with_padding(mut self, padding: f32) -> Self {
        self.padding = padding;
        self
    }

    fn resolved(self) -> Self {
        let font_size = if self.font_size.is_finite() && self.font_size > 0.0 {
            self.font_size
        } else {
            24.0
        };
        let char_advance = if self.char_advance.is_finite() && self.char_advance > 0.0 {
            self.char_advance
        } else {
            font_size * 1.12
        };
        let column_advance = if self.column_advance.is_finite() && self.column_advance > 0.0 {
            self.column_advance
        } else {
            font_size * 1.45
        };
        let max_column_height = self
            .max_column_height
            .filter(|h| h.is_finite() && *h > 0.0)
            .map(|h| h.max(char_advance));
        let padding = if self.padding.is_finite() {
            self.padding.max(0.0)
        } else {
            0.0
        };
        Self {
            font_size,
            char_advance,
            column_advance,
            max_column_height,
            punctuation_mode: self.punctuation_mode,
            padding,
        }
    }
}

/// One positioned character/cluster slot inside a [`VerticalTextLayout`].
#[derive(Clone, Debug, PartialEq)]
pub struct VerticalGlyphSlot {
    /// Logical X of the glyph cell's top-left corner inside the layout bounding box.
    pub x: f32,
    /// Logical Y of the glyph cell's top-left corner inside the layout bounding box.
    pub y: f32,
    /// Base character to render (may be a vertical presentation form such as `﹁` or `︱`).
    pub ch: char,
    /// Original base character before vertical punctuation mapping.
    pub source_ch: char,
    /// Full cluster text including any attached combining marks or variation selectors.
    pub cluster: String,
    /// Clockwise rotation in radians (`0.0` for upright glyphs, `FRAC_PI_2` for rotated).
    pub rotation_rad: f32,
    /// Zero-based column index (`0` = rightmost column, increasing leftward).
    pub column_index: usize,
    /// Zero-based slot index within its column.
    pub row_index: usize,
    /// True when the glyph should be centered optically in its column cell (e.g. `·`/`・`).
    pub centered: bool,
    pub width: f32,
    pub height: f32,
}

/// Framework-neutral UI layout node emitted by [`VerticalTextLayout::to_ui_nodes`].
#[derive(Clone, Debug, PartialEq)]
pub struct VerticalUiNode {
    pub rect: Rect,
    pub text: String,
    pub ch: char,
    pub rotation_rad: f32,
    pub column_index: usize,
    pub font_size: f32,
    pub centered: bool,
}

/// Deterministic `vertical-rl` layout output with positioned glyph slots and bounding box.
#[derive(Clone, Debug, PartialEq)]
pub struct VerticalTextLayout {
    pub slots: Vec<VerticalGlyphSlot>,
    pub width: f32,
    pub height: f32,
    pub column_count: usize,
    pub style: VerticalTextStyle,
}

fn is_combining_or_variation_selector(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x302A..=0x302F
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xE0100..=0xE01EF
            | 0x200D
    )
}

impl VerticalTextLayout {
    /// Lays out `text` in right-to-left vertical columns (`vertical-rl`), top-to-bottom per column.
    #[must_use]
    pub fn layout(text: &str, style: VerticalTextStyle) -> Self {
        let style = style.resolved();
        let mut raw_slots: Vec<VerticalGlyphSlot> = Vec::new();
        let mut column_index = 0usize;
        let mut row_index = 0usize;
        let mut cursor_y = 0.0f32;
        let mut pending_space = 0.0f32;
        let mut max_height = 0.0f32;
        let mut column_has_content = false;

        let mut chars = text.chars().peekable();
        while let Some(source_ch) = chars.next() {
            if source_ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                column_index += 1;
                row_index = 0;
                cursor_y = 0.0;
                pending_space = 0.0;
                column_has_content = false;
                continue;
            }
            if source_ch == '\n' {
                column_index += 1;
                row_index = 0;
                cursor_y = 0.0;
                pending_space = 0.0;
                column_has_content = false;
                continue;
            }
            // Handle spaces and tabs BEFORE generic `is_control()` filtering!
            // Defer whitespace advance until the next visible glyph arrives so trailing spaces
            // before `\n` never trigger an extra blank column.
            if matches!(source_ch, ' ' | '\t' | '\u{3000}') {
                if column_has_content {
                    let advance = match source_ch {
                        '\u{3000}' | '\t' => style.char_advance,
                        _ => style.char_advance * 0.45,
                    };
                    pending_space += advance;
                }
                continue;
            }
            if source_ch.is_control() {
                continue;
            }
            // Attach combining marks and CJK variation selectors to the preceding cluster slot
            // rather than allocating a separate vertical cell or causing spurious column wraps.
            if is_combining_or_variation_selector(source_ch)
                && pending_space == 0.0
                && let Some(prev) = raw_slots.last_mut()
                && prev.column_index == column_index
            {
                prev.cluster.push(source_ch);
                continue;
            }

            if let Some(limit) = style.max_column_height
                && column_has_content
                && cursor_y + pending_space + style.char_advance > limit
            {
                column_index += 1;
                row_index = 0;
                cursor_y = 0.0;
                pending_space = 0.0;
            } else if pending_space > 0.0 {
                cursor_y += pending_space;
                pending_space = 0.0;
            }

            let rule = map_vertical_punctuation(source_ch);
            let (ch, rotation_rad) = match style.punctuation_mode {
                VerticalPunctuationMode::VerticalPresentationForms => {
                    if rule.has_vertical_form {
                        (rule.vertical_char, 0.0)
                    } else {
                        (source_ch, rule.fallback_rotation_rad)
                    }
                }
                VerticalPunctuationMode::RotateOnly => (source_ch, rule.fallback_rotation_rad),
            };

            raw_slots.push(VerticalGlyphSlot {
                x: 0.0,
                y: style.padding + cursor_y,
                ch,
                source_ch,
                cluster: ch.to_string(),
                rotation_rad,
                column_index,
                row_index,
                centered: rule.centered,
                width: style.column_advance,
                height: style.char_advance,
            });
            cursor_y += style.char_advance;
            max_height = max_height.max(cursor_y);
            row_index += 1;
            column_has_content = true;
        }

        if raw_slots.is_empty() {
            return Self {
                slots: Vec::new(),
                width: 0.0,
                height: 0.0,
                column_count: 0,
                style,
            };
        }

        let column_count = raw_slots
            .iter()
            .map(|slot| slot.column_index)
            .max()
            .unwrap_or(0)
            + 1;
        for slot in &mut raw_slots {
            let rtl_col = column_count - 1 - slot.column_index;
            slot.x = style.padding + rtl_col as f32 * style.column_advance;
        }

        let width = style.padding * 2.0 + column_count as f32 * style.column_advance;
        let height = style.padding * 2.0 + max_height;
        Self {
            slots: raw_slots,
            width,
            height,
            column_count,
            style,
        }
    }

    /// Converts every positioned glyph slot into a UI layout node list offset by `origin`.
    #[must_use]
    pub fn to_ui_nodes(&self, origin: [f32; 2]) -> Vec<VerticalUiNode> {
        let [ox, oy] = origin;
        self.slots
            .iter()
            .map(|slot| VerticalUiNode {
                rect: Rect::new(ox + slot.x, oy + slot.y, slot.width, slot.height),
                text: slot.cluster.clone(),
                ch: slot.ch,
                rotation_rad: slot.rotation_rad,
                column_index: slot.column_index,
                font_size: self.style.font_size,
                centered: slot.centered,
            })
            .collect()
    }

    /// Appends positioned vertical glyphs into an existing Fret [`DrawList`].
    ///
    /// Uses real `skrifa` glyph ink bounds and advances to optically center glyphs inside each
    /// vertical cell before applying rotation (so `·`, `(`, `-`, etc. align cleanly on the
    /// column centerline). Falls back automatically from missing CJK vertical presentation forms
    /// to rotated horizontal forms.
    ///
    /// Returns the number of glyphs emitted.
    pub fn append_to_draw_list(
        &self,
        draw_list: &mut DrawList,
        origin: [f32; 2],
        color: Color,
        font_id: u32,
        face: &FontFace,
        scale_factor: f32,
    ) -> usize {
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let size_px_q4 = (self.style.font_size * scale * 16.0)
            .round()
            .clamp(1.0, u16::MAX as f32) as u16;
        let charmap = face.charmap();
        let font = FontRef::from_index(&face.bytes, face.face_index()).ok();
        let skrifa_size = Size::new(self.style.font_size);
        let location = LocationRef::default();
        let font_metrics = font
            .as_ref()
            .map(|font| font.metrics(skrifa_size, location));
        let glyph_metrics = font
            .as_ref()
            .map(|font| font.glyph_metrics(skrifa_size, location));

        let mut upright = Vec::with_capacity(self.slots.len());
        let mut rotated = Vec::new();

        for slot in &self.slots {
            // Check IVS variant mapping when a variation selector is attached to the cluster.
            let mapped = resolve_slot_glyph(&charmap, slot);
            let Some((gid, rotation_rad)) = mapped else {
                continue;
            };
            let Ok(glyph_id) = u16::try_from(gid.to_u32()) else {
                continue;
            };
            let key = GlyphKey {
                font_id,
                glyph_id,
                size_px_q4,
            };
            let cx = origin[0] + slot.x + slot.width * 0.5;
            let cy = origin[1] + slot.y + slot.height * 0.5;

            let bounds = glyph_metrics.as_ref().and_then(|gm| gm.bounds(gid));
            let advance = glyph_metrics
                .as_ref()
                .and_then(|gm| gm.advance_width(gid))
                .unwrap_or(self.style.font_size);
            let ink_cx = bounds.map_or(advance * 0.5, |b| 0.5 * (b.x_min + b.x_max));
            let ink_mid_y_up = bounds.map_or_else(
                || {
                    font_metrics
                        .as_ref()
                        .map_or(self.style.font_size * 0.35, |m| {
                            0.5 * (m.ascent + m.descent)
                        })
                },
                |b| 0.5 * (b.y_min + b.y_max),
            );
            let baseline_mid_y_up = font_metrics
                .as_ref()
                .map_or(self.style.font_size * 0.35, |m| {
                    0.5 * (m.ascent + m.descent)
                });

            let pen_x = cx - ink_cx;
            if rotation_rad.abs() <= f32::EPSILON {
                let pen_y = if slot.centered {
                    cy + ink_mid_y_up
                } else {
                    cy + baseline_mid_y_up
                };
                upright.push(PositionedGlyph {
                    key,
                    x: pen_x,
                    y: pen_y,
                });
            } else {
                // Center ink bounds strictly on `(cx, cy)` before rotating around `(cx, cy)`.
                let pen_y = cy + ink_mid_y_up;
                rotated.push((key, cx, cy, pen_x, pen_y, rotation_rad));
            }
        }

        let emitted = upright.len() + rotated.len();
        if !upright.is_empty() {
            draw_list.push_glyph_run(&upright, color);
        }
        for (key, cx, cy, pen_x, pen_y, angle) in rotated {
            let transform = Mat4::from_translation(nara_core::Vec3::new(cx, cy, 0.0))
                * Mat4::from_rotation_z(angle)
                * Mat4::from_translation(nara_core::Vec3::new(-cx, -cy, 0.0));
            draw_list.push_transform(transform.to_cols_array_2d());
            draw_list.push_glyph_run(
                &[PositionedGlyph {
                    key,
                    x: pen_x,
                    y: pen_y,
                }],
                color,
            );
            draw_list.push(DrawCmd::PopTransform);
        }
        emitted
    }

    /// Builds a standalone Fret [`DrawList`] for this vertical text layout.
    #[must_use]
    pub fn build_draw_list(
        &self,
        font_scope: FontScope,
        origin: [f32; 2],
        color: Color,
        font_id: u32,
        face: &FontFace,
        scale_factor: f32,
    ) -> DrawList {
        let mut list = DrawList::with_capacity(self.slots.len() + 2, self.slots.len());
        list.set_font_scope(font_scope);
        self.append_to_draw_list(&mut list, origin, color, font_id, face, scale_factor);
        list
    }
}

fn resolve_slot_glyph(
    charmap: &skrifa::charmap::Charmap<'_>,
    slot: &VerticalGlyphSlot,
) -> Option<(GlyphId, f32)> {
    // Honor Unicode Variation Selector (cmap format 14) when present in the cluster.
    let mut cluster_chars = slot.cluster.chars();
    let _base = cluster_chars.next();
    if let Some(selector) = cluster_chars.next()
        && matches!(selector as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
        && let Some(skrifa::charmap::MapVariant::Variant(id)) =
            charmap.map_variant(slot.ch, selector)
        && id.to_u32() != 0
    {
        return Some((id, slot.rotation_rad));
    }
    if let Some(id) = charmap.map(slot.ch).filter(|id| id.to_u32() != 0) {
        return Some((id, slot.rotation_rad));
    }
    if slot.ch != slot.source_ch
        && let Some(fallback) = charmap.map(slot.source_ch).filter(|id| id.to_u32() != 0)
    {
        let rule = map_vertical_punctuation(slot.source_ch);
        return Some((fallback, rule.fallback_rotation_rad));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_right_to_left_columns_with_centered_middle_dot_and_wrapping() {
        let style = VerticalTextStyle::new(20.0)
            .with_char_advance(24.0)
            .with_column_advance(32.0)
            .with_max_column_height(124.0);
        // 5 glyphs fit per column (5 * 24 = 120 <= 124): col 0 gets "建安十三年", col 1 gets "· 赤壁".
        let layout = VerticalTextLayout::layout("建安十三年 · 赤壁", style);
        assert_eq!(layout.column_count, 2);
        assert!((layout.width - 64.0).abs() < 1e-4);
        assert!(layout.height <= 124.0 + 1e-4);

        let col0: Vec<_> = layout
            .slots
            .iter()
            .filter(|s| s.column_index == 0)
            .collect();
        let col1: Vec<_> = layout
            .slots
            .iter()
            .filter(|s| s.column_index == 1)
            .collect();
        assert_eq!(col0.len(), 5);
        assert_eq!(col1.len(), 3);
        assert!((col0[0].x - 32.0).abs() < 1e-4);
        assert!((col1[0].x - 0.0).abs() < 1e-4);
        assert!(col0.windows(2).all(|w| w[1].y > w[0].y));

        let dot = layout.slots.iter().find(|s| s.source_ch == '·').unwrap();
        assert!(dot.centered);
        assert_eq!(dot.rotation_rad, 0.0);
    }

    #[test]
    fn tab_spacing_trailing_space_newline_and_combining_marks_behave_cleanly() {
        let style = VerticalTextStyle::new(20.0)
            .with_char_advance(24.0)
            .with_column_advance(32.0);
        // Tab advances vertically by one `char_advance` instead of being swallowed by `is_control()`.
        let tabbed = VerticalTextLayout::layout("甲\t乙", style);
        assert_eq!(tabbed.slots.len(), 2);
        assert!((tabbed.slots[1].y - tabbed.slots[0].y - 48.0).abs() < 1e-4);

        // Trailing space at column height limit followed by `\n` must NOT create an extra blank column.
        let tight = style.with_max_column_height(24.0);
        let no_blank = VerticalTextLayout::layout("甲 \n乙", tight);
        assert_eq!(no_blank.column_count, 2);
        assert_eq!(no_blank.slots.len(), 2);
        assert_eq!(no_blank.slots[0].column_index, 0);
        assert_eq!(no_blank.slots[1].column_index, 1);

        // Combining acute accent and CJK IVS attach to their base slot rather than creating extra cells.
        let combined = VerticalTextLayout::layout("e\u{0301}葛\u{E0100}", style);
        assert_eq!(combined.slots.len(), 2);
        assert_eq!(combined.slots[0].cluster, "e\u{0301}");
        assert_eq!(combined.slots[1].cluster, "葛\u{E0100}");
    }

    #[test]
    fn normalizes_cjk_vertical_punctuation_and_supports_rotate_only_mode() {
        let forms =
            VerticalTextLayout::layout("「張遼」《武神》—文遠", VerticalTextStyle::new(24.0));
        assert_eq!(forms.slots[0].ch, '﹁');
        assert_eq!(forms.slots[0].rotation_rad, 0.0);
        assert_eq!(forms.slots[3].ch, '﹂');
        assert_eq!(forms.slots[4].ch, '︽');
        assert_eq!(forms.slots[7].ch, '︾');
        assert_eq!(forms.slots[8].ch, '︱');
        assert!(forms.slots[8].centered);

        let rotated = VerticalTextLayout::layout(
            "「張遼」—",
            VerticalTextStyle::new(24.0).with_punctuation_mode(VerticalPunctuationMode::RotateOnly),
        );
        assert_eq!(rotated.slots[0].ch, '「');
        assert!((rotated.slots[0].rotation_rad - FRAC_PI_2).abs() < 1e-5);
        assert_eq!(rotated.slots[3].ch, '」');
        assert!((rotated.slots[3].rotation_rad - FRAC_PI_2).abs() < 1e-5);
        assert_eq!(rotated.slots[4].ch, '—');
        assert!((rotated.slots[4].rotation_rad - FRAC_PI_2).abs() < 1e-5);
    }

    #[test]
    fn draw_list_centers_actual_glyph_ink_bounds_for_middle_dot_and_rotated_brackets() {
        let face =
            FontFace::from_slice(include_bytes!("../assets/FiraSans-Regular.ttf"), 0).unwrap();
        let font = FontRef::from_index(&face.bytes, 0).unwrap();
        let gm = font.glyph_metrics(Size::new(20.0), LocationRef::default());

        let style = VerticalTextStyle::new(20.0)
            .with_char_advance(24.0)
            .with_column_advance(32.0);
        let layout = VerticalTextLayout::layout("·(-)", style);
        let draw_list = layout.build_draw_list(
            FontScope::new(1, 0),
            [10.0, 20.0],
            Color::WHITE,
            0,
            &face,
            1.0,
        );
        assert_eq!(draw_list.glyphs().len(), 4);

        // Verify '·' (slot 0, upright centered) ink center equals cell center (10 + 16, 20 + 12).
        let dot_glyph = draw_list.glyphs()[0];
        let dot_bounds = gm
            .bounds(GlyphId::new(u32::from(dot_glyph.key.glyph_id)))
            .unwrap();
        let dot_ink_cx = dot_glyph.x + 0.5 * (dot_bounds.x_min + dot_bounds.x_max);
        let dot_ink_cy = dot_glyph.y - 0.5 * (dot_bounds.y_min + dot_bounds.y_max);
        assert!((dot_ink_cx - 26.0).abs() < 0.05, "dot_ink_cx={dot_ink_cx}");
        assert!((dot_ink_cy - 32.0).abs() < 0.05, "dot_ink_cy={dot_ink_cy}");

        // Verify '(' (slot 1, rotated 90° CW) ink center equals cell center (10 + 16, 20 + 24 + 12)
        // before rotating around that same cell center!
        let paren_glyph = draw_list.glyphs()[1];
        let paren_bounds = gm
            .bounds(GlyphId::new(u32::from(paren_glyph.key.glyph_id)))
            .unwrap();
        let paren_ink_cx = paren_glyph.x + 0.5 * (paren_bounds.x_min + paren_bounds.x_max);
        let paren_ink_cy = paren_glyph.y - 0.5 * (paren_bounds.y_min + paren_bounds.y_max);
        assert!(
            (paren_ink_cx - 26.0).abs() < 0.05,
            "paren_ink_cx={paren_ink_cx}"
        );
        assert!(
            (paren_ink_cy - 56.0).abs() < 0.05,
            "paren_ink_cy={paren_ink_cy}"
        );
    }
}
