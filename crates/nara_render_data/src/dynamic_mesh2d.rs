//! Transactional indexed triangles in entity-local coordinates.
use crate::{
    Aabb2d, TextureRef,
    mesh2d::{MAX_MESH2D_INDICES, MAX_MESH2D_VERTICES},
};
use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::Vec2;
#[cfg(feature = "runtime")]
use nara_scene::spatial::Transform;
use std::{
    mem::{offset_of, size_of},
    sync::Arc,
};

/// Both tints use straight linear RGB (ADR-003). Light alpha controls opacity.
/// The dark tint uses `dark_color.rgb`. `dark_color.a` is reserved, unused
/// padding that preserves the 48-byte vertex layout. Only [`DynamicDraw2d::alpha_encoding`]
/// determines the texture encoding.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DynamicVertex2d {
    pub position: [f32; 2],
    pub uv: [f32; 2],
    pub color: [f32; 4],
    pub dark_color: [f32; 4],
}
const _: () = {
    assert!(size_of::<DynamicVertex2d>() == 48);
    assert!(offset_of!(DynamicVertex2d, position) == 0);
    assert!(offset_of!(DynamicVertex2d, uv) == 8);
    assert!(offset_of!(DynamicVertex2d, color) == 16);
    assert!(offset_of!(DynamicVertex2d, dark_color) == 32);
};

/// All modes output premultiplied RGB and use source-over alpha coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DynamicBlend2d {
    #[default]
    Normal,
    Additive,
    Multiply,
    Screen,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AlphaEncoding2d {
    #[default]
    Straight,
    Premultiplied,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DynamicDraw2d {
    pub texture: TextureRef,
    pub normal_texture: Option<AssetSlot<ImageAsset>>,
    /// Normal atlas region [min_u, min_v, max_u, max_v] in normalized coordinates.
    pub normal_uv_bounds: [f32; 4],
    /// Optional 8-bit / RGBA8 clipping mask texture (alpha channel supplies smooth coverage).
    pub mask_texture: Option<TextureRef>,
    /// When `true`, inverts the sampled mask alpha (`1.0 - mask_alpha`).
    pub mask_invert: bool,
    /// Optional entity-local bounds `[min_x, min_y, max_x, max_y]` projecting vertex positions
    /// into mask texture UV `[0, 1]^2` (Y-up to image Y-down; pixels outside `[0, 1]^2` have mask
    /// alpha `0.0`). When `None`, the mask texture is sampled using the vertex's albedo `uv`.
    pub mask_uv_bounds: Option<[f32; 4]>,
    pub first_index: u32,
    pub index_count: u32,
    pub blend: DynamicBlend2d,
    pub alpha_encoding: AlphaEncoding2d,
    pub two_color: bool,
    pub lit: bool,
}
impl DynamicDraw2d {
    pub fn new(texture: impl Into<TextureRef>, first_index: u32, index_count: u32) -> Self {
        let texture = texture.into();
        let alpha_encoding = match texture {
            TextureRef::Image(_) => AlphaEncoding2d::Straight,
            TextureRef::RenderTarget(_) => AlphaEncoding2d::Premultiplied,
        };
        Self {
            texture,
            normal_texture: None,
            normal_uv_bounds: [0., 0., 1., 1.],
            mask_texture: None,
            mask_invert: false,
            mask_uv_bounds: None,
            first_index,
            index_count,
            blend: DynamicBlend2d::Normal,
            alpha_encoding,
            two_color: false,
            lit: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DynamicMesh2dError {
    #[error("dynamic mesh write has not begun")]
    NotWriting,
    #[error("dynamic mesh capacity exceeded")]
    Capacity,
    #[error("non-finite vertex {0}")]
    NonFiniteVertex(usize),
    #[error("invalid index at {0}")]
    InvalidIndex(usize),
    #[error("invalid triangle range for draw {0}")]
    InvalidRange(usize),
    #[error("invalid normal atlas bounds for draw {0}")]
    InvalidBounds(usize),
}

/// Published as an immutable snapshot. Draw order is significant.
#[derive(Debug, Default, PartialEq)]
pub struct DynamicGeometry2d {
    pub vertices: Vec<DynamicVertex2d>,
    pub indices: Vec<u32>,
    pub draws: Vec<DynamicDraw2d>,
    pub bounds: Option<Aabb2d>,
    pub revision: u64,
}
impl DynamicGeometry2d {
    fn reset(&mut self) {
        self.vertices.clear();
        self.indices.clear();
        self.draws.clear();
        self.bounds = None;
    }
    fn validate(&mut self) -> Result<(), DynamicMesh2dError> {
        use DynamicMesh2dError::*;
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = -min;
        for (i, v) in self.vertices.iter().enumerate() {
            if !bytemuck::cast_slice::<_, f32>(std::slice::from_ref(v))
                .iter()
                .all(|x| x.is_finite())
            {
                return Err(NonFiniteVertex(i));
            }
            let p = Vec2::from_array(v.position);
            min = min.min(p);
            max = max.max(p);
        }
        if let Some(i) = self
            .indices
            .iter()
            .position(|&i| i as usize >= self.vertices.len())
        {
            return Err(InvalidIndex(i));
        }
        for (i, d) in self.draws.iter().enumerate() {
            if !d.index_count.is_multiple_of(3)
                || d.first_index
                    .checked_add(d.index_count)
                    .is_none_or(|end| end as usize > self.indices.len())
            {
                return Err(InvalidRange(i));
            }
            let [u, v, s, t] = d.normal_uv_bounds;
            if !(0. <= u && u < s && s <= 1. && 0. <= v && v < t && t <= 1.) {
                return Err(InvalidBounds(i));
            }
            if let Some([min_x, min_y, max_x, max_y]) = d.mask_uv_bounds {
                let span_x = max_x - min_x;
                let span_y = max_y - min_y;
                if !(min_x.is_finite()
                    && min_y.is_finite()
                    && max_x.is_finite()
                    && max_y.is_finite()
                    && span_x.is_finite()
                    && span_y.is_finite()
                    && span_x >= 1e-6
                    && span_y >= 1e-6)
                {
                    return Err(InvalidBounds(i));
                }
            }
        }
        self.bounds = (!self.vertices.is_empty()).then_some(Aabb2d { min, max });
        if self.indices.is_empty() {
            self.draws.clear();
        }
        Ok(())
    }
}

/// Double-buffered so extraction can retain the last complete frame during a write.
/// Cloning shares only published state. Beginning a write discards any unfinished one.
#[derive(Debug, Default)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Component), require(Transform))]
pub struct DynamicMesh2d {
    current: Arc<DynamicGeometry2d>,
    scratch: Arc<DynamicGeometry2d>,
    write: Option<Result<(), DynamicMesh2dError>>,
}
impl Clone for DynamicMesh2d {
    fn clone(&self) -> Self {
        Self {
            current: self.snapshot(),
            ..Self::default()
        }
    }
}
impl std::ops::Deref for DynamicMesh2d {
    type Target = DynamicGeometry2d;
    fn deref(&self) -> &Self::Target {
        &self.current
    }
}
impl DynamicMesh2d {
    pub fn snapshot(&self) -> Arc<DynamicGeometry2d> {
        Arc::clone(&self.current)
    }
    pub fn begin_write(&mut self) -> &mut Self {
        if let Some(frame) = Arc::get_mut(&mut self.scratch) {
            frame.reset()
        } else {
            self.scratch = Arc::default()
        }
        self.write = Some(Ok(()));
        self
    }
    fn stage(
        &mut self,
        append: impl FnOnce(&mut DynamicGeometry2d) -> Result<(), DynamicMesh2dError>,
    ) {
        if let Some(Ok(())) = self.write {
            self.write = Some(append(
                Arc::get_mut(&mut self.scratch).expect("private write buffer"),
            ));
        }
    }
    /// Capacity failures are latched until finish_write, including for subsequent appends.
    pub fn extend_vertices(&mut self, vertices: &[DynamicVertex2d]) {
        self.stage(|frame| extend(&mut frame.vertices, vertices, MAX_MESH2D_VERTICES))
    }
    pub fn extend_indices(&mut self, indices: &[u32]) {
        self.stage(|frame| extend(&mut frame.indices, indices, MAX_MESH2D_INDICES))
    }
    pub fn push_draw(&mut self, draw: DynamicDraw2d) {
        self.stage(|frame| {
            reserve(&mut frame.draws, 1, MAX_MESH2D_INDICES / 3)?;
            frame.draws.push(draw);
            Ok(())
        })
    }
    pub fn finish_write(&mut self) -> Result<(), DynamicMesh2dError> {
        self.write.take().ok_or(DynamicMesh2dError::NotWriting)??;
        let next = Arc::get_mut(&mut self.scratch).expect("private write buffer");
        next.validate()?;
        next.revision = self.current.revision.wrapping_add(1);
        std::mem::swap(&mut self.current, &mut self.scratch);
        Ok(())
    }
    /// Publish an empty frame while retaining vector capacity.
    pub fn clear(&mut self) {
        self.write = None;
        let revision = self.revision.wrapping_add(1);
        if let Some(frame) = Arc::get_mut(&mut self.current) {
            frame.reset();
            frame.revision = revision;
        } else {
            self.begin_write()
                .finish_write()
                .expect("empty geometry is valid");
        }
    }
}
fn reserve<T>(dst: &mut Vec<T>, count: usize, limit: usize) -> Result<(), DynamicMesh2dError> {
    if count > limit - dst.len() {
        return Err(DynamicMesh2dError::Capacity);
    }
    dst.try_reserve(count)
        .map_err(|_| DynamicMesh2dError::Capacity)
}
fn extend<T: Copy>(dst: &mut Vec<T>, values: &[T], limit: usize) -> Result<(), DynamicMesh2dError> {
    reserve(dst, values.len(), limit)?;
    dst.extend_from_slice(values);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use DynamicMesh2dError::*;
    fn triangle(mesh: &mut DynamicMesh2d) {
        mesh.begin_write();
        mesh.extend_vertices(
            &[[-3., 0.], [1., 5.], [2., -4.]].map(|position| DynamicVertex2d {
                position,
                ..Default::default()
            }),
        );
        mesh.extend_indices(&[0, 1, 2]);
        mesh.push_draw(DynamicDraw2d::new(
            TextureRef::render_target(crate::RenderImage2d::allocate_handle().unwrap()),
            0,
            3,
        ));
    }
    #[test]
    fn render_target_draw_defaults_to_premultiplied() {
        let target = TextureRef::render_target(crate::RenderImage2d::allocate_handle().unwrap());
        assert_eq!(
            DynamicDraw2d::new(target, 0, 3).alpha_encoding,
            AlphaEncoding2d::Premultiplied
        );
    }
    #[test]
    fn layout_bounds_and_reuse() {
        assert_eq!(size_of::<DynamicVertex2d>(), 48);
        let mut m = DynamicMesh2d::default();
        let mut slots = [0; 2];
        for i in 0..6 {
            triangle(&mut m);
            m.finish_write().unwrap();
            assert_eq!(
                m.bounds,
                Some(Aabb2d {
                    min: Vec2::new(-3., -4.),
                    max: Vec2::new(2., 5.)
                })
            );
            let ptr = m.vertices.as_ptr() as usize;
            if i < 2 {
                slots[i] = ptr
            } else {
                assert_eq!(ptr, slots[i % 2]);
            }
        }
        let capacities = |m: &DynamicMesh2d| {
            (
                m.vertices.capacity(),
                m.indices.capacity(),
                m.draws.capacity(),
            )
        };
        let c = capacities(&m);
        m.clear();
        assert_eq!(c, capacities(&m));
        assert!(m.draws.is_empty() && m.bounds.is_none());
        triangle(&mut m);
        m.finish_write().unwrap();
        m.begin_write().finish_write().unwrap();
        assert!(m.draws.is_empty());
        assert_eq!(m.revision, 9);
    }
    #[test]
    fn failed_writes_are_atomic() {
        let mut m = DynamicMesh2d::default();
        triangle(&mut m);
        m.finish_write().unwrap();
        let saved = m.snapshot();
        for field in 0..12 {
            triangle(&mut m);
            let mut v = DynamicVertex2d::default();
            bytemuck::cast_slice_mut::<_, f32>(std::slice::from_mut(&mut v))[field] = f32::NAN;
            m.extend_vertices(&[v]);
            assert_eq!(m.finish_write(), Err(NonFiniteVertex(3)));
        }
        for (start, count) in [(0, 2), (1, 3), (u32::MAX, 3)] {
            triangle(&mut m);
            let mut d = m.draws[0].clone();
            d.first_index = start;
            d.index_count = count;
            m.push_draw(d);
            assert_eq!(m.finish_write(), Err(InvalidRange(1)));
        }
        triangle(&mut m);
        m.extend_indices(&[3]);
        assert_eq!(m.finish_write(), Err(InvalidIndex(3)));
        triangle(&mut m);
        let mut d = m.draws[0].clone();
        d.normal_uv_bounds[0] = 1.;
        m.push_draw(d);
        assert_eq!(m.finish_write(), Err(InvalidBounds(1)));
        triangle(&mut m);
        m.extend_indices(&vec![0; MAX_MESH2D_INDICES]);
        assert_eq!(m.finish_write(), Err(Capacity));
        assert!(Arc::ptr_eq(&saved, &m.snapshot()));
    }
}
