use crate::text::{
    TextAlignment, TextLayoutError, TextLayoutRequest, TextPaintSnapshot, TextRect, TextTypography,
};
use thiserror::Error;

use crate::kernel::{UiImageId, UiPoint, UiResolvedBrush};

/// A monotonically assigned adapter revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiRevision(u64);

impl UiRevision {
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A logical length accepted by the first Flex/Absolute vocabulary.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum UiDimension {
    #[default]
    Auto,
    Px(f32),
    /// Fraction of the containing logical extent in the closed range `0.0..=1.0`.
    Percent(f32),
}

impl UiDimension {
    pub fn px(value: f32) -> Result<Self, UiStyleError> {
        validate_non_negative("dimension", value)?;
        Ok(Self::Px(value))
    }

    pub fn percent(value: f32) -> Result<Self, UiStyleError> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(UiStyleError::InvalidPercent { value });
        }
        Ok(Self::Percent(value))
    }

    #[must_use]
    pub const fn auto() -> Self {
        Self::Auto
    }

    pub(crate) fn validate(self) -> Result<(), UiStyleError> {
        match self {
            Self::Auto => Ok(()),
            Self::Px(value) => validate_non_negative("dimension", value),
            Self::Percent(value) => {
                if value.is_finite() && (0.0..=1.0).contains(&value) {
                    Ok(())
                } else {
                    Err(UiStyleError::InvalidPercent { value })
                }
            }
        }
    }

    fn validate_offset(self) -> Result<(), UiStyleError> {
        match self {
            Self::Px(value) if value.is_finite() => Ok(()),
            Self::Px(value) => Err(UiStyleError::InvalidFiniteValue {
                field: "offset",
                value,
            }),
            _ => self.validate(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiPositionMode {
    #[default]
    Flow,
    Absolute,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiFlexDirection {
    Row,
    #[default]
    Column,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiFlexWrap {
    #[default]
    NoWrap,
    Wrap,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiAlign {
    Start,
    Center,
    End,
    #[default]
    Stretch,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiJustify {
    #[default]
    Start,
    Center,
    End,
    SpaceBetween,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiOverflow {
    #[default]
    Visible,
    Clip,
}

/// Logical box edges in left, right, top, bottom order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiEdges {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
}

impl UiEdges {
    const ZERO: Self = Self {
        left: 0.0,
        right: 0.0,
        top: 0.0,
        bottom: 0.0,
    };

    pub fn all(value: f32) -> Result<Self, UiStyleError> {
        Self::new(value, value, value, value)
    }

    pub fn symmetric(horizontal: f32, vertical: f32) -> Result<Self, UiStyleError> {
        Self::new(horizontal, horizontal, vertical, vertical)
    }

    pub fn new(left: f32, right: f32, top: f32, bottom: f32) -> Result<Self, UiStyleError> {
        for (field, value) in [
            ("edges.left", left),
            ("edges.right", right),
            ("edges.top", top),
            ("edges.bottom", bottom),
        ] {
            validate_non_negative(field, value)?;
        }
        Ok(Self {
            left,
            right,
            top,
            bottom,
        })
    }

    #[must_use]
    pub const fn left(self) -> f32 {
        self.left
    }

    #[must_use]
    pub const fn right(self) -> f32 {
        self.right
    }

    #[must_use]
    pub const fn top(self) -> f32 {
        self.top
    }

    #[must_use]
    pub const fn bottom(self) -> f32 {
        self.bottom
    }

    fn validate(self) -> Result<(), UiStyleError> {
        Self::new(self.left, self.right, self.top, self.bottom).map(|_| ())
    }
}

/// Closed first-pass style vocabulary lowered privately to Taffy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiStyle {
    pub(crate) position_mode: UiPositionMode,
    pub(crate) width: UiDimension,
    pub(crate) height: UiDimension,
    pub(crate) min_width: UiDimension,
    pub(crate) min_height: UiDimension,
    pub(crate) max_width: UiDimension,
    pub(crate) max_height: UiDimension,
    pub(crate) left: UiDimension,
    pub(crate) right: UiDimension,
    pub(crate) top: UiDimension,
    pub(crate) bottom: UiDimension,
    pub(crate) flex_direction: UiFlexDirection,
    pub(crate) flex_wrap: UiFlexWrap,
    pub(crate) align_items: UiAlign,
    pub(crate) align_self: Option<UiAlign>,
    pub(crate) justify_content: UiJustify,
    pub(crate) gap: f32,
    pub(crate) padding: UiEdges,
    pub(crate) margin: UiEdges,
    pub(crate) flex_grow: f32,
    pub(crate) flex_shrink: f32,
    pub(crate) z_index: i32,
    pub(crate) visible: bool,
    pub(crate) overflow: UiOverflow,
    pub(crate) stacking_context: bool,
}

impl UiStyle {
    #[must_use]
    pub const fn flex() -> Self {
        Self {
            position_mode: UiPositionMode::Flow,
            width: UiDimension::Auto,
            height: UiDimension::Auto,
            min_width: UiDimension::Auto,
            min_height: UiDimension::Auto,
            max_width: UiDimension::Auto,
            max_height: UiDimension::Auto,
            left: UiDimension::Auto,
            right: UiDimension::Auto,
            top: UiDimension::Auto,
            bottom: UiDimension::Auto,
            flex_direction: UiFlexDirection::Column,
            flex_wrap: UiFlexWrap::NoWrap,
            align_items: UiAlign::Stretch,
            align_self: None,
            justify_content: UiJustify::Start,
            gap: 0.0,
            padding: UiEdges::ZERO,
            margin: UiEdges::ZERO,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            z_index: 0,
            visible: true,
            overflow: UiOverflow::Visible,
            stacking_context: false,
        }
    }

    #[must_use]
    pub const fn fill() -> Self {
        Self::flex()
            .with_width(UiDimension::Percent(1.0))
            .with_height(UiDimension::Percent(1.0))
    }

    #[must_use]
    pub const fn absolute(left: f32, top: f32, width: f32, height: f32) -> Self {
        Self::flex()
            .with_position_mode(UiPositionMode::Absolute)
            .with_left(UiDimension::Px(left))
            .with_top(UiDimension::Px(top))
            .with_width(UiDimension::Px(width))
            .with_height(UiDimension::Px(height))
    }

    #[must_use]
    pub const fn with_position_mode(mut self, value: UiPositionMode) -> Self {
        self.position_mode = value;
        self
    }

    #[must_use]
    pub const fn with_width(mut self, value: UiDimension) -> Self {
        self.width = value;
        self
    }

    #[must_use]
    pub const fn with_height(mut self, value: UiDimension) -> Self {
        self.height = value;
        self
    }

    #[must_use]
    pub const fn with_min_width(mut self, value: UiDimension) -> Self {
        self.min_width = value;
        self
    }

    #[must_use]
    pub const fn with_min_height(mut self, value: UiDimension) -> Self {
        self.min_height = value;
        self
    }

    #[must_use]
    pub const fn with_max_width(mut self, value: UiDimension) -> Self {
        self.max_width = value;
        self
    }

    #[must_use]
    pub const fn with_max_height(mut self, value: UiDimension) -> Self {
        self.max_height = value;
        self
    }

    #[must_use]
    pub const fn with_left(mut self, value: UiDimension) -> Self {
        self.left = value;
        self
    }

    #[must_use]
    pub const fn with_right(mut self, value: UiDimension) -> Self {
        self.right = value;
        self
    }

    #[must_use]
    pub const fn with_top(mut self, value: UiDimension) -> Self {
        self.top = value;
        self
    }

    #[must_use]
    pub const fn with_bottom(mut self, value: UiDimension) -> Self {
        self.bottom = value;
        self
    }

    #[must_use]
    pub const fn with_flex_direction(mut self, value: UiFlexDirection) -> Self {
        self.flex_direction = value;
        self
    }

    #[must_use]
    pub const fn with_flex_wrap(mut self, value: UiFlexWrap) -> Self {
        self.flex_wrap = value;
        self
    }

    #[must_use]
    pub const fn with_align_items(mut self, value: UiAlign) -> Self {
        self.align_items = value;
        self
    }

    #[must_use]
    pub const fn with_align_self(mut self, value: UiAlign) -> Self {
        self.align_self = Some(value);
        self
    }

    #[must_use]
    pub const fn with_justify_content(mut self, value: UiJustify) -> Self {
        self.justify_content = value;
        self
    }

    #[must_use]
    pub const fn with_gap(mut self, value: f32) -> Self {
        self.gap = value;
        self
    }

    #[must_use]
    pub const fn with_padding(mut self, value: UiEdges) -> Self {
        self.padding = value;
        self
    }

    #[must_use]
    pub const fn with_margin(mut self, value: UiEdges) -> Self {
        self.margin = value;
        self
    }

    #[must_use]
    pub const fn with_flex_grow(mut self, value: f32) -> Self {
        self.flex_grow = value;
        self
    }

    #[must_use]
    pub const fn with_flex_shrink(mut self, value: f32) -> Self {
        self.flex_shrink = value;
        self
    }

    #[must_use]
    pub const fn with_z_index(mut self, value: i32) -> Self {
        self.z_index = value;
        self
    }

    #[must_use]
    pub const fn with_visible(mut self, value: bool) -> Self {
        self.visible = value;
        self
    }

    #[must_use]
    pub const fn with_overflow(mut self, value: UiOverflow) -> Self {
        self.overflow = value;
        self
    }

    #[must_use]
    pub const fn with_stacking_context(mut self, value: bool) -> Self {
        self.stacking_context = value;
        self
    }

    #[must_use]
    pub const fn position_mode(self) -> UiPositionMode {
        self.position_mode
    }

    #[must_use]
    pub const fn width(self) -> UiDimension {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> UiDimension {
        self.height
    }

    #[must_use]
    pub const fn min_width(self) -> UiDimension {
        self.min_width
    }

    #[must_use]
    pub const fn min_height(self) -> UiDimension {
        self.min_height
    }

    #[must_use]
    pub const fn max_width(self) -> UiDimension {
        self.max_width
    }

    #[must_use]
    pub const fn max_height(self) -> UiDimension {
        self.max_height
    }

    #[must_use]
    pub const fn left(self) -> UiDimension {
        self.left
    }

    #[must_use]
    pub const fn right(self) -> UiDimension {
        self.right
    }

    #[must_use]
    pub const fn top(self) -> UiDimension {
        self.top
    }

    #[must_use]
    pub const fn bottom(self) -> UiDimension {
        self.bottom
    }

    #[must_use]
    pub const fn flex_direction(self) -> UiFlexDirection {
        self.flex_direction
    }

    #[must_use]
    pub const fn flex_wrap(self) -> UiFlexWrap {
        self.flex_wrap
    }

    #[must_use]
    pub const fn align_items(self) -> UiAlign {
        self.align_items
    }

    #[must_use]
    pub const fn align_self(self) -> Option<UiAlign> {
        self.align_self
    }

    #[must_use]
    pub const fn justify_content(self) -> UiJustify {
        self.justify_content
    }

    #[must_use]
    pub const fn gap(self) -> f32 {
        self.gap
    }

    #[must_use]
    pub const fn padding(self) -> UiEdges {
        self.padding
    }

    #[must_use]
    pub const fn margin(self) -> UiEdges {
        self.margin
    }

    #[must_use]
    pub const fn flex_grow(self) -> f32 {
        self.flex_grow
    }

    #[must_use]
    pub const fn flex_shrink(self) -> f32 {
        self.flex_shrink
    }

    #[must_use]
    pub const fn z_index(self) -> i32 {
        self.z_index
    }

    #[must_use]
    pub const fn visible(self) -> bool {
        self.visible
    }

    #[must_use]
    pub const fn overflow(self) -> UiOverflow {
        self.overflow
    }

    #[must_use]
    pub const fn stacking_context(self) -> bool {
        self.stacking_context
    }

    pub(crate) fn validate(self) -> Result<(), UiStyleError> {
        for dimension in [
            self.width,
            self.height,
            self.min_width,
            self.min_height,
            self.max_width,
            self.max_height,
        ] {
            dimension.validate()?;
        }
        for offset in [self.left, self.right, self.top, self.bottom] {
            offset.validate_offset()?;
        }
        validate_non_negative("gap", self.gap)?;
        self.padding.validate()?;
        self.margin.validate()?;
        validate_non_negative("flex_grow", self.flex_grow)?;
        validate_non_negative("flex_shrink", self.flex_shrink)?;
        if !(-1_000_000..=1_000_000).contains(&self.z_index) {
            return Err(UiStyleError::ZIndexOutOfRange {
                value: self.z_index,
            });
        }
        Ok(())
    }
}

impl Default for UiStyle {
    fn default() -> Self {
        Self::flex()
    }
}

/// A linear-sRGB color with a linear, unassociated (straight) alpha channel.
///
/// [`Self::rgba`] accepts linear RGB values. Use [`Self::from_srgb8`] or
/// [`Self::from_srgba8`] for encoded sRGB bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiColor {
    red: f32,
    green: f32,
    blue: f32,
    alpha: f32,
}

impl UiColor {
    /// Stores linear-sRGB RGB channels and straight alpha without conversion or premultiplication.
    #[must_use]
    pub const fn rgba(red: f32, green: f32, blue: f32, alpha: f32) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    /// Decodes 8-bit sRGB RGB channels with fully opaque alpha.
    #[must_use]
    pub fn from_srgb8(red: u8, green: u8, blue: u8) -> Self {
        Self::from_srgba8(red, green, blue, 255)
    }

    /// Decodes 8-bit sRGB RGB channels and normalizes 8-bit straight alpha.
    ///
    /// RGB uses the piecewise sRGB transfer function. Alpha is divided by 255 without applying
    /// the transfer function or premultiplying RGB.
    #[must_use]
    pub fn from_srgba8(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        fn decode(channel: u8) -> f32 {
            let encoded = f32::from(channel) / 255.0;
            if encoded <= 0.04045 {
                encoded / 12.92
            } else {
                ((encoded + 0.055) / 1.055).powf(2.4)
            }
        }

        Self::rgba(
            decode(red),
            decode(green),
            decode(blue),
            f32::from(alpha) / 255.0,
        )
    }

    /// Returns linear-sRGB red, green, blue and straight alpha without conversion.
    #[must_use]
    pub const fn components(self) -> [f32; 4] {
        [self.red, self.green, self.blue, self.alpha]
    }

    fn validate(self) -> Result<(), UiStyleError> {
        if self
            .components()
            .into_iter()
            .all(|channel| channel.is_finite() && (0.0..=1.0).contains(&channel))
        {
            Ok(())
        } else {
            Err(UiStyleError::InvalidColor)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiColorRole {
    Surface,
    Panel,
    PrimaryText,
    SecondaryText,
    Accent,
    Positive,
    Warning,
    Danger,
    Disabled,
    Focus,
}

/// An image subrectangle in normalized top-left-origin UV coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiImageRegion([f32; 4]);

impl UiImageRegion {
    pub const FULL: Self = Self([0.0, 0.0, 1.0, 1.0]);

    pub fn new(min_u: f32, min_v: f32, max_u: f32, max_v: f32) -> Result<Self, UiStyleError> {
        let edges = [min_u, min_v, max_u, max_v];
        if !edges.into_iter().all(|edge| (0.0..=1.0).contains(&edge))
            || min_u >= max_u
            || min_v >= max_v
        {
            return Err(UiStyleError::InvalidImageRegion);
        }
        Ok(Self(edges))
    }

    /// Returns minimum U/V followed by maximum U/V.
    #[must_use]
    pub const fn uv(self) -> [f32; 4] {
        self.0
    }
}

/// Stretchable image borders in source pixels, relative to the selected region.
/// One source pixel maps to one authored unit before DPI scaling and small-target collapse.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiNineSlice(UiEdges);

impl UiNineSlice {
    pub fn new(left: f32, right: f32, top: f32, bottom: f32) -> Result<Self, UiStyleError> {
        UiEdges::new(left, right, top, bottom).map(Self)
    }

    /// Returns left, right, top and bottom border widths.
    #[must_use]
    pub const fn borders(self) -> [f32; 4] {
        [self.0.left(), self.0.right(), self.0.top(), self.0.bottom()]
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiBrush {
    Solid(UiColor),
    Role(UiColorRole),
    Image {
        image: UiImageId,
        tint: UiColor,
        region: Option<UiImageRegion>,
        slice: Option<UiNineSlice>,
    },
}

impl UiBrush {
    fn validate(&self) -> Result<(), UiStyleError> {
        match self {
            Self::Solid(color) => color.validate(),
            Self::Role(_) => Ok(()),
            Self::Image { tint, .. } => tint.validate(),
        }
    }

    pub(crate) fn resolve(&self, theme: UiTheme) -> UiResolvedBrush {
        match self {
            Self::Solid(color) => UiResolvedBrush::Solid(*color),
            Self::Role(role) => UiResolvedBrush::Solid(theme.palette.color(*role)),
            Self::Image {
                image,
                tint,
                region,
                slice,
            } => UiResolvedBrush::Image {
                image: image.clone(),
                tint: *tint,
                region: *region,
                slice: *slice,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiBorder {
    width: f32,
    brush: UiBrush,
}

impl UiBorder {
    pub fn new(width: f32, brush: UiBrush) -> Result<Self, UiStyleError> {
        validate_non_negative("border.width", width)?;
        brush.validate()?;
        if matches!(&brush, UiBrush::Image { .. }) {
            return Err(UiStyleError::ImageBorderUnsupported);
        }
        Ok(Self { width, brush })
    }

    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    #[must_use]
    pub const fn brush(&self) -> &UiBrush {
        &self.brush
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiCornerRadii {
    top_left: f32,
    top_right: f32,
    bottom_right: f32,
    bottom_left: f32,
}

impl UiCornerRadii {
    pub fn all(value: f32) -> Result<Self, UiStyleError> {
        Self::new(value, value, value, value)
    }

    /// Sets radii clockwise from the top-left corner in authored units.
    pub fn new(
        top_left: f32,
        top_right: f32,
        bottom_right: f32,
        bottom_left: f32,
    ) -> Result<Self, UiStyleError> {
        for radius in [top_left, top_right, bottom_right, bottom_left] {
            validate_non_negative("corner_radius", radius)?;
        }
        Ok(Self {
            top_left,
            top_right,
            bottom_right,
            bottom_left,
        })
    }

    #[must_use]
    pub const fn values(self) -> [f32; 4] {
        [
            self.top_left,
            self.top_right,
            self.bottom_right,
            self.bottom_left,
        ]
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UiVisual {
    pub(crate) background: Option<UiBrush>,
    pub(crate) border: Option<UiBorder>,
    pub(crate) radii: UiCornerRadii,
}

impl UiVisual {
    #[must_use]
    pub fn solid(color: UiColor) -> Self {
        Self {
            background: Some(UiBrush::Solid(color)),
            border: None,
            radii: UiCornerRadii {
                top_left: 0.0,
                top_right: 0.0,
                bottom_right: 0.0,
                bottom_left: 0.0,
            },
        }
    }

    #[must_use]
    pub fn role(role: UiColorRole) -> Self {
        Self {
            background: Some(UiBrush::Role(role)),
            border: None,
            radii: UiCornerRadii {
                top_left: 0.0,
                top_right: 0.0,
                bottom_right: 0.0,
                bottom_left: 0.0,
            },
        }
    }

    #[must_use]
    pub fn image(image: UiImageId, tint: UiColor) -> Self {
        Self {
            background: Some(UiBrush::Image {
                image,
                tint,
                region: None,
                slice: None,
            }),
            border: None,
            radii: UiCornerRadii::default(),
        }
    }

    /// Selects the sampled region of an image background.
    #[must_use]
    pub fn with_image_region(mut self, region: UiImageRegion) -> Self {
        if let Some(UiBrush::Image {
            region: current, ..
        }) = &mut self.background
        {
            *current = Some(region);
        }
        self
    }

    /// Gives an image background fixed edges and a stretchable center.
    /// The image supplies the sliced corners. An authored border keeps its corner radii.
    #[must_use]
    pub fn with_nine_slice(mut self, slice: UiNineSlice) -> Self {
        if let Some(UiBrush::Image { slice: current, .. }) = &mut self.background {
            *current = Some(slice);
        }
        self
    }

    #[must_use]
    pub fn with_background(mut self, brush: UiBrush) -> Self {
        self.background = Some(brush);
        self
    }

    #[must_use]
    pub fn with_border(mut self, border: UiBorder) -> Self {
        self.border = Some(border);
        self
    }

    #[must_use]
    pub fn with_radii(mut self, radii: UiCornerRadii) -> Self {
        self.radii = radii;
        self
    }

    #[must_use]
    pub const fn background(&self) -> Option<&UiBrush> {
        self.background.as_ref()
    }

    #[must_use]
    pub const fn border(&self) -> Option<&UiBorder> {
        self.border.as_ref()
    }

    #[must_use]
    pub const fn radii(&self) -> UiCornerRadii {
        self.radii
    }

    pub(crate) fn validate(&self) -> Result<(), UiStyleError> {
        if let Some(background) = &self.background {
            background.validate()?;
        }
        if let Some(border) = &self.border {
            validate_non_negative("border.width", border.width)?;
            border.brush.validate()?;
            if matches!(&border.brush, UiBrush::Image { .. }) {
                return Err(UiStyleError::ImageBorderUnsupported);
            }
        }
        for radius in self.radii.values() {
            validate_non_negative("corner_radius", radius)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiTextAlignment {
    #[default]
    Start,
    Center,
    End,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiTextOverflow {
    #[default]
    Wrap,
    Clip,
}

/// Bounded display text shaped by the compiler. Prepared editing layouts use [`UiPreparedText`].
#[derive(Clone, Debug, PartialEq)]
pub struct UiText {
    pub(crate) content: String,
    pub(crate) typography: TextTypography,
    pub(crate) brush: UiBrush,
    pub(crate) alignment: UiTextAlignment,
    pub(crate) overflow: UiTextOverflow,
    pub(crate) semantic_text: Option<String>,
}

impl UiText {
    pub fn new(content: impl Into<String>, logical_size: f32) -> Result<Self, UiStyleError> {
        let typography =
            TextTypography::new(logical_size).map_err(|_| UiStyleError::InvalidTextSize {
                value: logical_size,
            })?;
        Ok(Self::from_typography(content, typography))
    }

    #[must_use]
    pub fn from_typography(content: impl Into<String>, typography: TextTypography) -> Self {
        Self {
            content: content.into(),
            typography,
            brush: UiBrush::Role(UiColorRole::PrimaryText),
            alignment: UiTextAlignment::Start,
            overflow: UiTextOverflow::Wrap,
            semantic_text: None,
        }
    }

    #[must_use]
    pub const fn with_typography(mut self, typography: TextTypography) -> Self {
        self.typography = typography;
        self
    }

    /// Replaces display content while preserving authored typography, brush, alignment and
    /// semantic-text policy.
    #[must_use]
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    #[must_use]
    pub fn with_brush(mut self, brush: UiBrush) -> Self {
        self.brush = brush;
        self
    }

    #[must_use]
    pub const fn with_alignment(mut self, alignment: UiTextAlignment) -> Self {
        self.alignment = alignment;
        self
    }

    #[must_use]
    pub const fn with_overflow(mut self, overflow: UiTextOverflow) -> Self {
        self.overflow = overflow;
        self
    }

    #[must_use]
    pub fn with_semantic_text(mut self, text: impl Into<String>) -> Self {
        self.semantic_text = Some(text.into());
        self
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub const fn logical_size(&self) -> f32 {
        self.typography.logical_size()
    }

    #[must_use]
    pub const fn typography(&self) -> TextTypography {
        self.typography
    }

    #[must_use]
    pub const fn brush(&self) -> &UiBrush {
        &self.brush
    }

    #[must_use]
    pub const fn alignment(&self) -> UiTextAlignment {
        self.alignment
    }

    #[must_use]
    pub const fn overflow(&self) -> UiTextOverflow {
        self.overflow
    }

    #[must_use]
    pub fn semantic_text(&self) -> Option<&str> {
        self.semantic_text.as_deref()
    }

    pub(crate) fn request(
        &self,
        wrap_width: Option<f32>,
        scale_factor: f32,
    ) -> Result<TextLayoutRequest, TextLayoutError> {
        let alignment = match self.alignment {
            UiTextAlignment::Start => TextAlignment::Start,
            UiTextAlignment::Center => TextAlignment::Center,
            UiTextAlignment::End => TextAlignment::End,
        };
        let mut request = TextLayoutRequest::from_typography(self.content.clone(), self.typography)
            .with_alignment(alignment)
            .with_scale_factor(scale_factor)?;
        if self.overflow == UiTextOverflow::Wrap
            && let Some(width) = wrap_width.filter(|width| *width > 0.0)
        {
            request = request.with_wrap_width(width)?;
        }
        Ok(request)
    }

    pub(crate) fn validate(&self) -> Result<(), UiStyleError> {
        self.brush.validate()?;
        if matches!(&self.brush, UiBrush::Image { .. }) {
            return Err(UiStyleError::ImageTextUnsupported);
        }
        if self
            .semantic_text
            .as_ref()
            .is_some_and(|text| text.len() > 16 * 1024)
        {
            return Err(UiStyleError::SemanticTextTooLong);
        }
        Ok(())
    }
}

/// An immutable editing snapshot with a paint brush and optional committed-text semantics.
///
/// Measurement uses the snapshot's exact full dimensions. Drawing prepares a glyph window from
/// the final inherited/content clip; no independent size, wrapping or alignment can disagree
/// with the editing layout. The complete display source still consumes candidate input budget.
#[derive(Clone, Debug, PartialEq)]
pub struct UiPreparedText {
    pub(crate) snapshot: TextPaintSnapshot,
    pub(crate) brush: UiBrush,
    pub(crate) semantic_text: Option<String>,
    pub(crate) draw_offset: UiPoint,
    pub(crate) editing: Option<Box<UiTextEditingDecoration>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UiTextEditingDecoration {
    pub(crate) selection: Vec<TextRect>,
    pub(crate) caret: Option<TextRect>,
    pub(crate) composition: Vec<TextRect>,
}

impl UiPreparedText {
    #[must_use]
    pub fn new(snapshot: TextPaintSnapshot) -> Self {
        Self {
            snapshot,
            brush: UiBrush::Role(UiColorRole::PrimaryText),
            semantic_text: None,
            draw_offset: UiPoint::default(),
            editing: None,
        }
    }

    /// Typography belongs to the adopted editing snapshot and cannot be overridden at paint time.
    #[must_use]
    pub fn typography(&self) -> TextTypography {
        self.snapshot.typography()
    }

    /// Moves the snapshot's draw origin inside the unchanged content clip and measured box.
    /// Values are authored logical offsets; admission rejects non-finite coordinates.
    #[must_use]
    pub fn with_draw_offset(mut self, offset: UiPoint) -> Self {
        self.draw_offset = offset;
        self
    }

    #[must_use]
    pub const fn draw_offset(&self) -> UiPoint {
        self.draw_offset
    }

    /// Paints selection below the glyphs and the caret and composition underlines above them.
    /// Rectangles use text-local coordinates and follow the draw offset under the text clip.
    #[must_use]
    pub fn with_editing_decoration(
        mut self,
        selection: Vec<TextRect>,
        caret: Option<TextRect>,
        composition: Vec<TextRect>,
    ) -> Self {
        self.editing = Some(Box::new(UiTextEditingDecoration {
            selection,
            caret,
            composition,
        }));
        self
    }

    #[must_use]
    pub fn with_brush(mut self, brush: UiBrush) -> Self {
        self.brush = brush;
        self
    }

    #[must_use]
    pub fn with_semantic_text(mut self, text: impl Into<String>) -> Self {
        self.semantic_text = Some(text.into());
        self
    }

    pub(crate) fn validate(&self) -> Result<(), UiStyleError> {
        for (field, value) in [
            ("prepared_text.draw_offset.x", self.draw_offset.x()),
            ("prepared_text.draw_offset.y", self.draw_offset.y()),
        ] {
            if !value.is_finite() {
                return Err(UiStyleError::InvalidFiniteValue { field, value });
            }
        }
        if let Some(editing) = &self.editing {
            for rect in editing
                .selection
                .iter()
                .chain(&editing.caret)
                .chain(&editing.composition)
            {
                if ![rect.x0, rect.y0, rect.x1, rect.y1]
                    .into_iter()
                    .all(f32::is_finite)
                    || !(rect.x1 - rect.x0).is_finite()
                    || !(rect.y1 - rect.y0).is_finite()
                    || rect.x1 < rect.x0
                    || rect.y1 < rect.y0
                {
                    return Err(UiStyleError::InvalidEditingDecoration);
                }
            }
        }
        self.brush.validate()?;
        if matches!(&self.brush, UiBrush::Image { .. }) {
            return Err(UiStyleError::ImageTextUnsupported);
        }
        if self
            .semantic_text
            .as_ref()
            .is_some_and(|text| text.len() > 16 * 1024)
        {
            return Err(UiStyleError::SemanticTextTooLong);
        }
        Ok(())
    }
}

/// Typed colors for the first-party theme roles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiThemePalette {
    pub surface: UiColor,
    pub panel: UiColor,
    pub primary_text: UiColor,
    pub secondary_text: UiColor,
    pub accent: UiColor,
    pub positive: UiColor,
    pub warning: UiColor,
    pub danger: UiColor,
    pub disabled: UiColor,
    pub focus: UiColor,
}

impl UiThemePalette {
    fn color(self, role: UiColorRole) -> UiColor {
        match role {
            UiColorRole::Surface => self.surface,
            UiColorRole::Panel => self.panel,
            UiColorRole::PrimaryText => self.primary_text,
            UiColorRole::SecondaryText => self.secondary_text,
            UiColorRole::Accent => self.accent,
            UiColorRole::Positive => self.positive,
            UiColorRole::Warning => self.warning,
            UiColorRole::Danger => self.danger,
            UiColorRole::Disabled => self.disabled,
            UiColorRole::Focus => self.focus,
        }
    }

    fn validate(self) -> Result<(), UiStyleError> {
        for color in [
            self.surface,
            self.panel,
            self.primary_text,
            self.secondary_text,
            self.accent,
            self.positive,
            self.warning,
            self.danger,
            self.disabled,
            self.focus,
        ] {
            color.validate()?;
        }
        Ok(())
    }
}

impl Default for UiThemePalette {
    fn default() -> Self {
        Self {
            surface: UiColor::rgba(0.04, 0.05, 0.06, 1.0),
            panel: UiColor::rgba(0.10, 0.12, 0.14, 1.0),
            primary_text: UiColor::rgba(0.94, 0.96, 0.97, 1.0),
            secondary_text: UiColor::rgba(0.66, 0.72, 0.75, 1.0),
            accent: UiColor::rgba(0.10, 0.72, 0.82, 1.0),
            positive: UiColor::rgba(0.19, 0.72, 0.38, 1.0),
            warning: UiColor::rgba(0.93, 0.66, 0.18, 1.0),
            danger: UiColor::rgba(0.88, 0.25, 0.23, 1.0),
            disabled: UiColor::rgba(0.40, 0.43, 0.45, 1.0),
            focus: UiColor::rgba(0.95, 0.82, 0.31, 1.0),
        }
    }
}

/// Immutable revisioned theme snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiTheme {
    revision: UiRevision,
    pub(crate) palette: UiThemePalette,
}

impl UiTheme {
    pub fn new(revision: u64, palette: UiThemePalette) -> Result<Self, UiStyleError> {
        let revision = UiRevision::new(revision).ok_or(UiStyleError::ZeroRevision)?;
        palette.validate()?;
        Ok(Self { revision, palette })
    }

    #[must_use]
    pub const fn revision(self) -> UiRevision {
        self.revision
    }

    #[must_use]
    pub const fn palette(self) -> UiThemePalette {
        self.palette
    }
}

impl Default for UiTheme {
    fn default() -> Self {
        Self {
            revision: UiRevision(1),
            palette: UiThemePalette::default(),
        }
    }
}

fn validate_non_negative(field: &'static str, value: f32) -> Result<(), UiStyleError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(UiStyleError::InvalidFiniteValue { field, value })
    }
}

#[derive(Clone, Debug, Error, PartialEq)]
pub enum UiStyleError {
    #[error("UI style field {field} has invalid finite value {value}")]
    InvalidFiniteValue { field: &'static str, value: f32 },
    #[error("UI percentage {value} is outside 0.0..=1.0")]
    InvalidPercent { value: f32 },
    #[error("UI z-index {value} is outside the supported range")]
    ZIndexOutOfRange { value: i32 },
    #[error("UI color contains a non-finite or out-of-range channel")]
    InvalidColor,
    #[error("UI text size {value} is outside (0, 256]")]
    InvalidTextSize { value: f32 },
    #[error("UI semantic text exceeds 16 KiB")]
    SemanticTextTooLong,
    #[error("UI image brushes are not supported for borders")]
    ImageBorderUnsupported,
    #[error("UI image brushes are not supported for text")]
    ImageTextUnsupported,
    #[error("UI image region must have ordered edges in 0.0..=1.0")]
    InvalidImageRegion,
    #[error("UI text editing decoration must have finite, ordered edges")]
    InvalidEditingDecoration,
    #[error("UI revision must be non-zero")]
    ZeroRevision,
}
