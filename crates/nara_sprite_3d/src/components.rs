use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::Component;
use nara_render_data::RenderLayers;
pub use nara_scene::components::Sprite3dFilterMode;
use nara_scene::spatial::Transform;
use nara_sprite_anim::TextureRegion;

/// Maximum number of visible layers composited by [`Sprite3dLayers`].
pub const MAX_SPRITE3D_LAYERS: usize = 16;

/// Axis along which [`Sprite3dDepthMap`] displaces fragment depth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Sprite3dDepthMapAxis {
    /// Displace along the sprite card's geometric front normal (camera-invariant 2.5D relief).
    #[default]
    PlaneNormal,
    /// Displace along the camera view ray (classic fixed-camera isometric depth plate).
    ViewRay,
}

/// Optional grayscale depth map for 2.5D painted backdrops and relief sprites.
#[derive(Debug, Clone)]
pub struct Sprite3dDepthMap {
    pub image: AssetSlot<ImageAsset>,
    /// Physical displacement in meters when `depth_map.r == 0.0`
    /// (positive = toward front/camera, negative = further back).
    pub near_offset: f32,
    /// Physical displacement in meters when `depth_map.r == 1.0`.
    pub far_offset: f32,
    pub axis: Sprite3dDepthMapAxis,
}

impl Sprite3dDepthMap {
    #[must_use]
    pub fn new(image: impl Into<AssetSlot<ImageAsset>>, near_offset: f32, far_offset: f32) -> Self {
        Self {
            image: image.into(),
            near_offset,
            far_offset,
            axis: Sprite3dDepthMapAxis::default(),
        }
    }

    #[must_use]
    pub fn with_axis(mut self, axis: Sprite3dDepthMapAxis) -> Self {
        self.axis = axis;
        self
    }
}

/// Orientation of the visible card. The local front is +Z and up is +Y.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Sprite3dFacingMode {
    Fixed,
    #[default]
    CylindricalY,
    Spherical,
    /// Fraction of camera elevation applied to the card, from upright to fully facing.
    TiltedCylindrical {
        pitch_compensation: f32,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Sprite3dShadowPolicy {
    None,
    /// Cast from the entity's XY plane independently of camera orientation.
    FollowTransform,
    #[default]
    FaceLight,
    /// An upright, light-facing card with its foot at the given local height.
    ShadowProxy {
        size: Vec2,
        y_offset: f32,
    },
}

/// Larger keys draw last at equal depth. The default uses only the explicit order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Sprite3dSortMode {
    #[default]
    Default,
    /// Lower world-space feet appear in front. Bias adds to the order in world units.
    FootY { bias: f32 },
}

/// Additive rim drawn only where solid scene geometry hides this sprite.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sprite3dOccludedSilhouette {
    pub color: LinearRgb,
    pub strength: f32,
    /// Required separation from the occluder along the view axis, in meters.
    pub min_depth_gap: f32,
    pub outline_width_texels: f32,
}
impl Sprite3dOccludedSilhouette {
    #[must_use]
    pub const fn warm_default() -> Self {
        Self {
            color: LinearRgb::new(1., 0.72, 0.30),
            strength: 0.85,
            min_depth_gap: 0.16,
            outline_width_texels: 1.,
        }
    }
}
impl Default for Sprite3dOccludedSilhouette {
    fn default() -> Self {
        Self::warm_default()
    }
}

/// Alpha-tested sprite in world space. Size and pivot describe the untrimmed canvas.
/// Authored scenes supply this component through [`crate::Sprite3dSource`].
#[derive(Component, Clone, Debug)]
#[require(Transform)]
#[component(on_discard = crate::authored::discard_sprite)]
pub struct Sprite3d {
    pub image: AssetSlot<ImageAsset>,
    /// Linear tangent-space RGB, sharing the albedo atlas layout.
    pub normal_map: Option<AssetSlot<ImageAsset>>,
    /// Full canvas dimensions in world units at unit transform scale.
    pub size: Vec2,
    /// Y-up normalized anchor relative to canvas center. Bottom center is (0, -0.5).
    pub pivot: Vec2,
    pub uv_rect: TextureRegion,
    /// Extra Y-up offset in fractions of the original canvas, mirrored with the image.
    pub trim_offset: Vec2,
    pub flip_x: bool,
    pub flip_y: bool,
    pub tint: Color,
    /// Linear white hit flash, from zero (off) to one (solid white).
    pub flash_white: f32,
    /// Alpha zero disables the four-neighbor outline.
    pub outline_color: Color,
    pub outline_width_texels: f32,
    pub alpha_cutoff: f32,
    pub facing_mode: Sprite3dFacingMode,
    /// Blend the shading normal toward world +Y for overhead lighting.
    pub normal_bend: f32,
    /// Wrap amount for diffuse light near the terminator, in 0..=1.
    pub wrap_diffuse: f32,
    pub rim_color: LinearRgb,
    pub rim_strength: f32,
    /// Temporal history rejection weight for covered pixels.
    pub reactive_strength: f32,
    /// Bloom contribution multiplier in `0.0..=1.0`.
    pub bloom_contribution: f32,
    /// Texture filtering mode (`Linear`, `SharpBilinear`, or bit-exact `Nearest`).
    pub filter_mode: Sprite3dFilterMode,
    /// Optional grayscale depth map for 2.5D painted backdrops.
    pub depth_map: Option<Sprite3dDepthMap>,
    pub shadow_policy: Sprite3dShadowPolicy,
    pub cast_local_shadows: bool,
    pub receive_shadows: bool,
    /// Continuously scales directional shadow darkening in `0.0..=1.0`.
    pub directional_shadow_strength: f32,
    /// Hue-preserving minimum diffuse irradiance floor (`0.0` disables).
    pub min_diffuse_luminance: f32,
    /// C1 soft-knee diffuse irradiance ceiling (`0.0` disables / unlimited).
    pub max_diffuse_multiplier: f32,
    /// An explicit RenderLayers component on the entity overrides this mask.
    pub render_layers: RenderLayers,
    pub double_sided: bool,
    pub sort_mode: Sprite3dSortMode,
    /// Added to the sort key. Larger values win equal-depth overlaps.
    pub sort_order: f32,
    pub occluded_silhouette: Option<Sprite3dOccludedSilhouette>,
}

impl Sprite3d {
    #[must_use]
    pub fn new(image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        Self {
            image: image.into(),
            normal_map: None,
            size: Vec2::ONE,
            pivot: Vec2::new(0., -0.5),
            uv_rect: TextureRegion::FULL,
            trim_offset: Vec2::ZERO,
            flip_x: false,
            flip_y: false,
            tint: Color::WHITE,
            flash_white: 0.,
            outline_color: Color {
                a: 0.,
                ..Color::BLACK
            },
            outline_width_texels: 1.,
            alpha_cutoff: 0.5,
            facing_mode: Default::default(),
            normal_bend: 0.,
            wrap_diffuse: 0.,
            rim_color: LinearRgb::WHITE,
            rim_strength: 0.,
            reactive_strength: 0.85,
            bloom_contribution: 1.0,
            filter_mode: Sprite3dFilterMode::SharpBilinear,
            depth_map: None,
            shadow_policy: Default::default(),
            cast_local_shadows: true,
            receive_shadows: true,
            directional_shadow_strength: 1.0,
            min_diffuse_luminance: 0.0,
            max_diffuse_multiplier: 0.0,
            render_layers: Default::default(),
            double_sided: true,
            sort_mode: Sprite3dSortMode::Default,
            sort_order: 0.,
            occluded_silhouette: None,
        }
    }
    #[must_use]
    pub fn with_occluded_silhouette(mut self, value: Sprite3dOccludedSilhouette) -> Self {
        self.occluded_silhouette = Some(value);
        self
    }
    #[must_use]
    pub fn with_sort_mode(mut self, value: Sprite3dSortMode) -> Self {
        self.sort_mode = value;
        self
    }
    #[must_use]
    pub fn with_sort_order(mut self, value: f32) -> Self {
        self.sort_order = value;
        self
    }
    #[must_use]
    pub fn with_normal_map(mut self, image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        self.normal_map = Some(image.into());
        self
    }
    #[must_use]
    pub fn with_outline(mut self, color: Color, width_texels: f32) -> Self {
        self.outline_color = color;
        self.outline_width_texels = width_texels;
        self
    }
    #[must_use]
    pub fn with_rim(mut self, color: LinearRgb, strength: f32) -> Self {
        self.rim_color = color;
        self.rim_strength = strength;
        self
    }
    #[must_use]
    pub fn with_size(mut self, value: Vec2) -> Self {
        self.size = value;
        self
    }
    #[must_use]
    pub fn with_pivot(mut self, value: Vec2) -> Self {
        self.pivot = value;
        self
    }
    #[must_use]
    pub fn with_uv_rect(mut self, value: TextureRegion) -> Self {
        self.uv_rect = value;
        self
    }
    #[must_use]
    pub fn with_facing_mode(mut self, value: Sprite3dFacingMode) -> Self {
        self.facing_mode = value;
        self
    }
    #[must_use]
    pub fn with_shadow_policy(mut self, value: Sprite3dShadowPolicy) -> Self {
        self.shadow_policy = value;
        self
    }
    #[must_use]
    pub fn with_tint(mut self, value: Color) -> Self {
        self.tint = value;
        self
    }
    #[must_use]
    pub fn with_render_layers(mut self, value: RenderLayers) -> Self {
        self.render_layers = value;
        self
    }
    #[must_use]
    pub fn with_alpha_cutoff(mut self, value: f32) -> Self {
        self.alpha_cutoff = value;
        self
    }
    #[must_use]
    pub fn with_flip_x(mut self, value: bool) -> Self {
        self.flip_x = value;
        self
    }
    #[must_use]
    pub fn with_flip_y(mut self, value: bool) -> Self {
        self.flip_y = value;
        self
    }
    #[must_use]
    pub fn with_normal_bend(mut self, value: f32) -> Self {
        self.normal_bend = value;
        self
    }
    #[must_use]
    pub fn with_wrap_diffuse(mut self, value: f32) -> Self {
        self.wrap_diffuse = value;
        self
    }
    #[must_use]
    pub fn with_reactive_strength(mut self, value: f32) -> Self {
        self.reactive_strength = value;
        self
    }
    #[must_use]
    pub fn with_flash_white(mut self, value: f32) -> Self {
        self.flash_white = value;
        self
    }
    #[must_use]
    pub fn with_bloom_contribution(mut self, value: f32) -> Self {
        self.bloom_contribution = value;
        self
    }
    #[must_use]
    pub fn with_filter_mode(mut self, value: Sprite3dFilterMode) -> Self {
        self.filter_mode = value;
        self
    }
    #[must_use]
    pub fn with_depth_map(mut self, depth_map: Sprite3dDepthMap) -> Self {
        self.depth_map = Some(depth_map);
        self
    }
    #[must_use]
    pub fn with_cast_local_shadows(mut self, value: bool) -> Self {
        self.cast_local_shadows = value;
        self
    }
    #[must_use]
    pub fn with_receive_shadows(mut self, value: bool) -> Self {
        self.receive_shadows = value;
        self
    }
    #[must_use]
    pub fn with_directional_shadow_strength(mut self, value: f32) -> Self {
        self.directional_shadow_strength = value;
        self
    }
    #[must_use]
    pub fn with_min_diffuse_luminance(mut self, value: f32) -> Self {
        self.min_diffuse_luminance = value;
        self
    }
    #[must_use]
    pub fn with_max_diffuse_multiplier(mut self, value: f32) -> Self {
        self.max_diffuse_multiplier = value;
        self
    }
    #[must_use]
    pub fn with_double_sided(mut self, value: bool) -> Self {
        self.double_sided = value;
        self
    }
    #[must_use]
    pub fn with_trim_offset(mut self, value: Vec2) -> Self {
        self.trim_offset = value;
        self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sprite3dDirectionMode {
    #[default]
    FourWay,
    EightWay,
}

/// Y-up offset from the center of the visible quad, in fractions of its full extent.
#[derive(Debug, Clone, PartialEq)]
pub struct Sprite3dSocket {
    pub name: String,
    pub offset: Vec2,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sprite3dSlice {
    /// Region inside the active animation frame, or absolute UVs without animation.
    pub uv_rect: TextureRegion,
    pub flip_x: bool,
    pub sockets: Vec<Sprite3dSocket>,
}
impl Sprite3dSlice {
    pub fn new(uv_rect: TextureRegion) -> Self {
        Self {
            uv_rect,
            flip_x: false,
            sockets: Vec::new(),
        }
    }
}

/// One direction slot inside a 2D row × column directional sprite sheet.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sprite3dDirectionalRow {
    /// Row index relative to [`Sprite3dDirectionalGrid::row_offset`].
    pub row: u32,
    /// Mirror the cell horizontally (e.g. for 5-row mirrored 8-way sheets).
    pub flip_x: bool,
    /// Named sockets in Y-up fractional quad coordinates.
    pub sockets: Vec<Sprite3dSocket>,
}

impl Sprite3dDirectionalRow {
    #[must_use]
    pub fn new(row: u32) -> Self {
        Self {
            row,
            flip_x: false,
            sockets: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_flip_x(mut self, flip_x: bool) -> Self {
        self.flip_x = flip_x;
        self
    }

    #[must_use]
    pub fn with_sockets(mut self, sockets: Vec<Sprite3dSocket>) -> Self {
        self.sockets = sockets;
        self
    }
}

/// Uniform 2D grid layout (`row = direction`, `col = animation frame`) for [`Sprite3dDirectionalSet`].
#[derive(Debug, Clone, PartialEq)]
pub struct Sprite3dDirectionalGrid {
    /// Total columns in the sprite sheet (sanitized `>= 1`).
    pub cols: u32,
    /// Total rows in the sprite sheet (sanitized `>= 1`).
    pub rows: u32,
    /// Direction slot mappings ordered front-first around `+Y`.
    pub direction_rows: Vec<Sprite3dDirectionalRow>,
    /// Base row offset added to each direction's `row` to switch action strips in O(1).
    pub row_offset: u32,
    /// First column of the active action clip (clamped to `0..cols`).
    pub col_start: u32,
    /// Number of columns in the active action clip (`0` = all remaining columns from `col_start`).
    pub col_count: u32,
    /// Fallback column index when no [`nara_sprite_anim::SpriteFrameState`] is attached.
    pub frame_col: u32,
}

impl Sprite3dDirectionalGrid {
    #[must_use]
    pub fn uniform(cols: u32, rows: u32, direction_rows: Vec<Sprite3dDirectionalRow>) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            direction_rows,
            row_offset: 0,
            col_start: 0,
            col_count: 0,
            frame_col: 0,
        }
    }

    /// Standard 4-way layout (front=0, right=1, back=2, left=3).
    #[must_use]
    pub fn four_way(cols: u32, rows: u32) -> Self {
        Self::uniform(
            cols,
            rows,
            (0..4).map(Sprite3dDirectionalRow::new).collect(),
        )
    }

    /// Standard 8-way layout (rows 0..8 front-first rotating around `+Y`).
    #[must_use]
    pub fn eight_way(cols: u32, rows: u32) -> Self {
        Self::uniform(
            cols,
            rows,
            (0..8).map(Sprite3dDirectionalRow::new).collect(),
        )
    }

    /// 5-row mirrored 8-way layout:
    /// front=0, front-right=1, right=2, back-right=3, back=4,
    /// back-left=3+flip_x, left=2+flip_x, front-left=1+flip_x.
    #[must_use]
    pub fn eight_way_mirrored_five_rows(cols: u32, rows: u32) -> Self {
        Self::uniform(
            cols,
            rows,
            vec![
                Sprite3dDirectionalRow::new(0),
                Sprite3dDirectionalRow::new(1),
                Sprite3dDirectionalRow::new(2),
                Sprite3dDirectionalRow::new(3),
                Sprite3dDirectionalRow::new(4),
                Sprite3dDirectionalRow::new(3).with_flip_x(true),
                Sprite3dDirectionalRow::new(2).with_flip_x(true),
                Sprite3dDirectionalRow::new(1).with_flip_x(true),
            ],
        )
    }

    #[must_use]
    pub fn with_row_offset(mut self, row_offset: u32) -> Self {
        self.row_offset = row_offset;
        self
    }

    #[must_use]
    pub fn with_col_range(mut self, col_start: u32, col_count: u32) -> Self {
        self.col_start = col_start;
        self.col_count = col_count;
        self
    }

    #[must_use]
    pub fn with_frame_col(mut self, frame_col: u32) -> Self {
        self.frame_col = frame_col;
        self
    }
}

/// Slots start at the front and rotate around +Y (from +Z toward +X).
#[derive(Debug, Clone, Component, Default)]
pub struct Sprite3dDirectionalSet {
    /// World direction. Zero follows the entity's local +Z axis.
    pub logical_facing: Vec3,
    pub mode: Sprite3dDirectionMode,
    /// Missing slots use the sprite's original region and animation.
    pub slices: Vec<Sprite3dSlice>,
    /// Optional 2D row × column sheet layout (`row = direction`, `col = animation frame`).
    pub grid: Option<Sprite3dDirectionalGrid>,
}

impl Sprite3dDirectionalSet {
    #[must_use]
    pub fn from_grid(mode: Sprite3dDirectionMode, grid: Sprite3dDirectionalGrid) -> Self {
        Self {
            logical_facing: Vec3::ZERO,
            mode,
            slices: Vec::new(),
            grid: Some(grid),
        }
    }

    #[must_use]
    pub fn four_way_grid(cols: u32, rows: u32) -> Self {
        Self::from_grid(
            Sprite3dDirectionMode::FourWay,
            Sprite3dDirectionalGrid::four_way(cols, rows),
        )
    }

    #[must_use]
    pub fn eight_way_grid(cols: u32, rows: u32) -> Self {
        Self::from_grid(
            Sprite3dDirectionMode::EightWay,
            Sprite3dDirectionalGrid::eight_way(cols, rows),
        )
    }

    #[must_use]
    pub fn eight_way_mirrored_five_rows(cols: u32, rows: u32) -> Self {
        Self::from_grid(
            Sprite3dDirectionMode::EightWay,
            Sprite3dDirectionalGrid::eight_way_mirrored_five_rows(cols, rows),
        )
    }

    #[must_use]
    pub fn with_logical_facing(mut self, logical_facing: Vec3) -> Self {
        self.logical_facing = logical_facing;
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ResolvedSprite3dDirection<'a> {
    pub index: usize,
    pub slice: Option<&'a Sprite3dSlice>,
    pub grid_row: Option<&'a Sprite3dDirectionalRow>,
}

/// One composited layer in [`Sprite3dLayers`].
#[derive(Debug, Clone)]
pub struct Sprite3dLayer {
    pub image: AssetSlot<ImageAsset>,
    pub normal_map: Option<AssetSlot<ImageAsset>>,
    pub tint: Color,
    pub visible: bool,
}

impl Sprite3dLayer {
    #[must_use]
    pub fn new(image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        Self {
            image: image.into(),
            normal_map: None,
            tint: Color::WHITE,
            visible: true,
        }
    }

    #[must_use]
    pub fn with_normal_map(mut self, image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        self.normal_map = Some(image.into());
        self
    }

    #[must_use]
    pub fn with_tint(mut self, tint: Color) -> Self {
        self.tint = tint;
        self
    }

    #[must_use]
    pub fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }
}

/// Optional multi-layer stack composited into a cached GPU atlas before rendering.
///
/// When present with at least one visible resolved layer, all passes (including lighting,
/// outlines, occluded silhouettes, `flash_white`, and shadows) operate on the single
/// composited sheet. When empty or all layers are hidden, rendering falls back cleanly
/// to [`Sprite3d::image`].
#[derive(Component, Debug, Clone, Default)]
pub struct Sprite3dLayers {
    pub layers: Vec<Sprite3dLayer>,
}

impl Sprite3dLayers {
    #[must_use]
    pub fn new(layers: impl Into<Vec<Sprite3dLayer>>) -> Self {
        Self {
            layers: layers.into(),
        }
    }
}
